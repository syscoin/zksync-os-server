mod call_fees;

mod config;

pub use config::{RateLimits, RpcConfig};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::watch;

mod eth_call_handler;
mod pending_parent;
pub use eth_call_handler::EthCallHandler;
mod eth_fill_transaction_handler;
mod eth_filter;
mod eth_impl;
mod eth_pubsub_impl;
mod interop_commitment_tree;
mod metrics;
mod ots_impl;
mod private_payments;
pub use private_payments::committed_private_profile_marker;
mod result;
mod rpc_storage;
mod simulate;
pub use rpc_storage::{ReadRpcStorage, RpcStorage};
#[cfg(test)]
mod checked_frame_replay;
mod debug_impl;
mod imt;
pub mod js_tracer;
mod limits;
mod log_proof_utils;
mod method_filter_middleware;
mod monitoring_middleware;
mod net_impl;
mod rate_limit_middleware;
mod sandbox;
mod storage_proof;
mod trace_filter;
mod tx_forwarder;
pub use tx_forwarder::{TxForwardEndpoint, TxForwarder};
mod tx_handler;
mod txpool_impl;
mod types;
mod unstable_impl;
mod web3_impl;
mod zks_impl;

use crate::debug_impl::DebugNamespace;
use crate::eth_filter::EthFilterNamespace;
use crate::eth_impl::EthNamespace;
use crate::eth_pubsub_impl::EthPubsubNamespace;
use crate::limits::{Limiter, LoggingLimiter};
use crate::method_filter_middleware::MethodFiltering;
use crate::monitoring_middleware::Monitoring;
use crate::net_impl::NetNamespace;
use crate::ots_impl::OtsNamespace;
use crate::rate_limit_middleware::RateLimiting;
use crate::txpool_impl::TxpoolNamespace;
use crate::unstable_impl::UnstableNamespace;
use crate::web3_impl::Web3Namespace;
use crate::zks_impl::ZksNamespace;
use alloy::primitives::Address;
use alloy::providers::DynProvider;
use anyhow::Context;
use hyper::Method;
use jsonrpsee::RpcModule;
use jsonrpsee::server::{BatchRequestConfig, ServerBuilder, ServerConfigBuilder};
use jsonrpsee::ws_client::RpcServiceBuilder;
use reth_rpc_eth_types::EthSubscriptionIdProvider;
use reth_tasks::Runtime;
use tower_http::cors::{Any, CorsLayer};
use zksync_os_genesis::GenesisInputSource;
use zksync_os_mempool::subpools::l2::L2Subpool;
use zksync_os_rpc_api::debug::DebugApiServer;
use zksync_os_rpc_api::eth::EthApiServer;
use zksync_os_rpc_api::filter::EthFilterApiServer;
use zksync_os_rpc_api::net::NetApiServer;
use zksync_os_rpc_api::ots::OtsApiServer;
use zksync_os_rpc_api::pubsub::EthPubSubApiServer;
use zksync_os_rpc_api::txpool::TxpoolApiServer;
use zksync_os_rpc_api::unstable::UnstableApiServer;
use zksync_os_rpc_api::web3::Web3ApiServer;
use zksync_os_rpc_api::zks::ZksApiServer;
use zksync_os_storage_api::BlockContext;
use zksync_os_tx_validators::policy_client::PolicyClient;
use zksync_os_types::TransactionAcceptanceState;

#[allow(clippy::too_many_arguments)]
pub async fn spawn<RpcStorage: ReadRpcStorage, Mempool: L2Subpool>(
    config: RpcConfig,
    registered_frame_genesis: Option<alloy::primitives::B256>,
    listener: tokio::net::TcpListener,
    chain_id: u64,
    bridgehub_address: Address,
    bytecode_supplier_address: Address,
    storage: RpcStorage,
    mempool: Mempool,
    genesis_input_source: Arc<dyn GenesisInputSource>,
    acceptance_state: watch::Receiver<TransactionAcceptanceState>,
    last_constructed_block_context: watch::Receiver<Option<BlockContext>>,
    tx_forwarder: Option<TxForwarder>,
    l1_provider: DynProvider,
    policy_client: Option<PolicyClient>,
    runtime: &Runtime,
    wait_for_db: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    metrics::register_task_monitor();

    use zk_os_api_0_5_6::frame_profile::FrameProfile;
    let mut rpc = RpcModule::new(());
    let profile = if let Some(genesis) = config.local_private_payments_genesis {
        anyhow::ensure!(
            chain_id == 31337
                && listener.local_addr()?.ip().is_loopback()
                && tx_forwarder.is_none(),
            "private payments require a local 31337 main node"
        );
        let profile = private_payments::checked_genesis(31337, &storage, genesis)?;
        match profile {
            FrameProfile::Legacy => {
                private_payments::register(&mut rpc, storage.clone(), genesis, || true)?
            }
            FrameProfile::Canonical => anyhow::ensure!(
                registered_frame_genesis == Some(genesis),
                "canonical frame RPC requires the pinned tree root registered on settlement"
            ),
            _ => anyhow::bail!("unsupported private frame genesis"),
        }
        profile
    } else if chain_id == zk_os_api_0_5_6::frame_profile::ZKSYS_CHAIN_ID {
        let genesis = registered_frame_genesis
            .ok_or_else(|| anyhow::anyhow!("5757 requires a registered Frame genesis"))?;
        anyhow::ensure!(
            private_payments::checked_genesis(chain_id, &storage, genesis)?
                == FrameProfile::Canonical,
            "5757 requires the canonical zkSYS guest"
        );
        FrameProfile::Canonical
    } else if registered_frame_genesis.is_some() {
        // A read-only canonical node must also refuse legacy writes before they reach the pool.
        FrameProfile::Canonical
    } else {
        FrameProfile::Disabled
    };
    let eth_call_handler = EthCallHandler::new(
        config.clone(),
        storage.clone(),
        chain_id,
        last_constructed_block_context.clone(),
        policy_client.clone(),
    );
    rpc.merge(
        EthNamespace::new(
            config.clone(),
            storage.clone(),
            mempool.clone(),
            eth_call_handler.clone(),
            profile,
            chain_id,
            acceptance_state,
            tx_forwarder,
            policy_client,
            last_constructed_block_context,
        )
        .into_rpc(),
    )?;
    let eth_filter = EthFilterNamespace::new(config.clone(), storage.clone(), mempool.clone());
    rpc.merge(eth_filter.clone().into_rpc())?;
    rpc.merge(
        EthPubsubNamespace::new(storage.clone(), mempool.clone(), runtime.clone()).into_rpc(),
    )?;
    rpc.merge(
        ZksNamespace::new(
            bridgehub_address,
            bytecode_supplier_address,
            storage.clone(),
            genesis_input_source,
            chain_id,
            l1_provider,
            eth_call_handler.clone(),
        )
        .into_rpc(),
    )?;
    rpc.merge(OtsNamespace::new(storage.clone()).into_rpc())?;
    rpc.merge(DebugNamespace::new(storage.clone(), eth_call_handler).into_rpc())?;
    rpc.merge(TxpoolNamespace::new(mempool.clone()).into_rpc())?;
    rpc.merge(NetNamespace::new(chain_id).into_rpc())?;
    rpc.merge(Web3Namespace.into_rpc())?;
    rpc.merge(UnstableNamespace::new(storage).into_rpc())?;

    // Add a CORS middleware for handling HTTP requests.
    // This middleware does affect the response, including appropriate
    // headers to satisfy CORS. Because any origins are allowed, the
    // "Access-Control-Allow-Origin: *" header is appended to the response.
    let cors = CorsLayer::new()
        // Allow `POST` when accessing the resource
        .allow_methods([Method::POST])
        // Allow requests from any origin
        .allow_origin(Any)
        .allow_headers([hyper::header::CONTENT_TYPE]);
    let middleware = tower::ServiceBuilder::new().layer(cors);

    let max_response_size_bytes = config.max_response_size_bytes();
    let parallel_batches = config.parallel_batches;
    let limiter = LoggingLimiter::new(Limiter::new(config.rate_limits.clone().into_limits()));
    let rate_limit_logging = LoggingLimiter::run(limiter.clone());
    let method_filter = Arc::new(config.method_filter.clone());
    // Snapshot the registered method names so monitoring can bound metric label cardinality:
    // any other method name (e.g. junk sent to pollute metrics) is collapsed to a single label.
    let known_methods = Arc::new(rpc.method_names().collect::<HashSet<&'static str>>());
    let rpc_middleware = RpcServiceBuilder::new()
        // Monitoring is outermost so rate-limited responses still appear in error metrics.
        .layer_fn(move |service| {
            Monitoring::new(
                service,
                max_response_size_bytes,
                known_methods.clone(),
                parallel_batches,
            )
        })
        .layer_fn(move |service| MethodFiltering::new(service, method_filter.clone()))
        .layer_fn(move |service| RateLimiting::new(service, limiter.clone()));

    let server_config = ServerConfigBuilder::default()
        .max_connections(config.max_connections)
        .max_request_body_size(config.max_request_size_bytes())
        .max_response_body_size(config.max_response_size_bytes())
        .set_batch_request_config(BatchRequestConfig::Limit(config.max_batch_size))
        // `IdProvider` that generates hex-encoded numeric ids as expected in Ethereum
        .set_id_provider(EthSubscriptionIdProvider::default())
        .build();
    let server_builder = ServerBuilder::default()
        .set_config(server_config)
        .set_http_middleware(middleware)
        .set_rpc_middleware(rpc_middleware);

    let local_addr = listener
        .local_addr()
        .context("failed to get RPC listener local address")?;
    tracing::info!(
        "Starting JSON-RPC server at {local_addr} (configured: {})",
        config.address
    );
    let server = server_builder
        .build_from_tcp(
            listener
                .into_std()
                .context("failed to convert RPC listener to std")?,
        )
        .context("Failed building HTTP JSON-RPC server")?;

    runtime.spawn_critical_with_graceful_shutdown_signal("rpc server", |shutdown| async move {
        tokio::pin!(shutdown);

        tokio::select! {
            _ready = wait_for_db => {}
            _guard = &mut shutdown => {
                return;
            }
        }

        let server_handle = server.start(rpc);
        tokio::select! {
            // The JSON-RPC server stopped on its own before shutdown was requested.
            _ = server_handle.clone().stopped() => {
                // Note: this cannot trigger due to graceful `server_handle.stop()` below as they
                // are in different mutually exclusive tokio::select branches.
                panic!("RPC server stopped unexpectedly");
            }
            // The stale-filter cleanup loop exited unexpectedly; this task also ends in that case.
            _ = eth_filter.watch_and_clear_stale_filters() => {
                unreachable!("eth_filter.watch_and_clear_stale_filters() is an infinite loop")
            }
            _ = rate_limit_logging => {
                unreachable!("LoggingLimiter::run is an infinite loop")
            }
            // Graceful shutdown was requested; stop accepting RPC traffic and wait for the server to exit.
            _guard = &mut shutdown => {
                server_handle.stop().expect("failed to stop server");
                server_handle.stopped().await;
                tracing::info!("RPC server graceful shutdown complete");
            }
        }
    });

    Ok(())
}

/// The local fixture advances one second per block. Admission and sealing must
/// agree on the VM timestamp and the canonical parent hash, even after replay.
pub fn ordinary_fixture_context(
    replay: &dyn zksync_os_storage_api::ReadReplay,
) -> anyhow::Result<BlockContext> {
    use anyhow::Context as _;
    let height = replay.latest_record();
    let parent = replay
        .get_context(height)
        .context("missing fixture parent")?;
    let hash = replay
        .canonical_hash(height)
        .context("missing fixture header hash")?;
    anyhow::ensure!(
        parent.block_number == height,
        "fixture parent height mismatch"
    );
    Ok(BlockContext {
        block_number: height.checked_add(1).context("fixture height overflow")?,
        timestamp: parent
            .timestamp
            .checked_add(1)
            .context("fixture timestamp overflow")?,
        block_hashes: parent.block_hashes.push(hash),
        ..parent
    })
}

/// Normal Ethereum submission and receipt handlers used by the settlement-free local fixture.
pub fn ordinary_private_fixture_rpc<S: ReadRpcStorage, M: L2Subpool>(
    config: RpcConfig,
    storage: S,
    pool: M,
) -> anyhow::Result<RpcModule<()>> {
    let genesis = config
        .local_private_payments_genesis
        .ok_or_else(|| anyhow::anyhow!("missing pinned fixture genesis"))?;
    anyhow::ensure!(
        config
            .address
            .parse::<std::net::SocketAddr>()?
            .ip()
            .is_loopback(),
        "expected loopback"
    );
    let profile = private_payments::checked_genesis(31337, &storage, genesis)?;
    let fixture_limit = config.ordinary_fixture_max_blocks;
    let capacity_pool = pool.clone();
    let capacity_storage = storage.clone();
    let has_capacity = move || {
        fixture_limit.is_none_or(|max| {
            let pending = capacity_pool.pool_size().total as u64;
            capacity_storage
                .replay_storage()
                .latest_record()
                .saturating_add(pending)
                < max
        })
    };
    let (_, ctx) = watch::channel(None);
    let (_, active) = watch::channel(TransactionAcceptanceState::Accepting);
    let handler = EthCallHandler::new(config.clone(), storage.clone(), 31337, ctx.clone(), None);
    let mut module = RpcModule::new(());
    module.merge(
        EthNamespace::new(
            config,
            storage.clone(),
            pool,
            handler,
            profile,
            31337,
            active,
            None,
            None,
            ctx,
        )
        .into_rpc(),
    )?;
    let mut allowed = vec![
        "eth_sendRawTransaction",
        "eth_getTransactionReceipt",
        "eth_getTransactionByHash",
        "eth_getBlockByNumber",
        "eth_getBalance",
        "eth_getTransactionCount",
        "eth_getStorageAt",
        "eth_chainId",
        "eth_blockNumber",
    ];
    if profile == zk_os_api_0_5_6::frame_profile::FrameProfile::Canonical {
        allowed.extend([
            "eth_getCode",
            "eth_call",
            "eth_getBlockByHash",
            "eth_getRawTransactionByHash",
        ]);
    }
    let unused: Vec<_> = module
        .method_names()
        .filter(|n| !allowed.contains(n))
        .collect();
    for n in unused {
        module.remove_method(n);
    }
    if profile == zk_os_api_0_5_6::frame_profile::FrameProfile::Legacy {
        private_payments::register(&mut module, storage, genesis, has_capacity)?;
    }
    Ok(module)
}
