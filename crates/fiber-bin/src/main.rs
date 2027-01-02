use ckb_chain_spec::ChainSpec;
use ckb_resource::Resource;
use core::default::Default;
use fnn::actors::RootActor;
use fnn::cch::CchArgs;
use fnn::ckb::client::CkbRpcClient;
use fnn::ckb::contracts::TypeIDResolver;
#[cfg(debug_assertions)]
use fnn::ckb::contracts::{get_cell_deps, Contract};
use fnn::ckb::{
    contracts::try_init_contracts_context, CkbChainActor, CkbChainMessage, SweeperActor,
    SweeperMessage,
};
use fnn::event_handler::forward_event_to_client;
#[cfg(feature = "lsp")]
use fnn::fiber::network::PublicNetworkCommand;
use fnn::fiber::{
    graph::NetworkGraph,
    network::{init_chain_hash, NetworkActorMessage},
};
#[cfg(feature = "lsp")]
use fnn::fiber_types::Privkey;
#[cfg(feature = "lsp")]
use fnn::lsp::{BiscuitTokenIssuer, FiberTenantRuntimeFactory, LspService, LspServiceArgs};
use fnn::rpc::server::start_rpc;
use fnn::store::actor::{StoreActor, StoreActorInitializationParameter};
use fnn::store::open_store_with_migration;
use fnn::store::restore::{lock_store, restore};
#[cfg(feature = "lsp")]
use fnn::store::NodeNamespace;
use fnn::store::{MigrationPlan, MigrationProgress};
use fnn::tasks::{
    cancel_tasks_and_wait_for_completion, new_tokio_cancellation_token, new_tokio_task_tracker,
    TaskTrackerWithCancellation,
};
use fnn::watchtower::{
    WatchtowerActor, WatchtowerMessage, DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECONDS,
};
use fnn::ExitMessage;
use fnn::{start_network, CchActor, Config, NetworkServiceEvent};
use jsonrpsee::http_client::HttpClientBuilder;
use jsonrpsee::ws_client::{HeaderMap, HeaderValue};
use ractor::{Actor, ActorRef};
#[cfg(debug_assertions)]
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::select;
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, error, info, info_span, trace};
use tracing_subscriber::{field::MakeExt, fmt, fmt::format, EnvFilter};

mod drop_v1_channel;

const ASSUME_WATCHTOWER_ACTOR_ALIVE: &str = "watchtower actor must be alive";

fn validate_watchtower_config(
    fiber_config: &fnn::FiberConfig,
    lsp_enabled: bool,
) -> Result<(), ExitMessage> {
    let disable_built_in = fiber_config.disable_built_in_watchtower.unwrap_or_default();
    if fiber_config.standalone_watchtower_rpc_url.is_none() && disable_built_in {
        return ExitMessage::err(
            "fiber config requires standalone watchtower rpc url or built-in watchtower to be enabled"
                .to_string(),
        );
    }
    if lsp_enabled && disable_built_in {
        return ExitMessage::err(
            "LSP service requires the built-in watchtower to be enabled (disable_built_in_watchtower cannot be true)"
                .to_string(),
        );
    }
    Ok(())
}

fn cli_confirm(plan: MigrationPlan) -> bool {
    eprintln!("{}", plan.message);
    if plan.has_break_change {
        eprintln!(
            "WARNING: This migration contains breaking changes. \
             You should shutdown all channels and backup your data."
        );
    }
    eprint!("Continue? [y/N] ");
    std::io::stderr().flush().unwrap();

    let mut input = String::new();
    std::io::stdin().read_line(&mut input).unwrap();
    input.trim().eq_ignore_ascii_case("y") || input.trim().eq_ignore_ascii_case("yes")
}

fn cli_progress(progress: MigrationProgress) {
    eprintln!(
        "[{}/{}] {}",
        progress.current_step, progress.total_steps, progress.message
    );
}

pub fn main() -> Result<(), ExitMessage> {
    // Set the process-wide policy before Tokio starts any worker threads. RocksDB creates
    // files from background threads throughout the lifetime of the node.
    #[cfg(unix)]
    {
        use nix::sys::stat::{umask, Mode};

        umask(Mode::from_bits_truncate(0o077));
    }

    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("drop-v1-channel")) {
        let mut sub_args = Vec::new();
        for arg in std::env::args_os().skip(2) {
            sub_args.push(
                arg.into_string()
                    .map_err(|_| ExitMessage("subcommand arguments must be valid UTF-8".into()))?,
            );
        }
        drop_v1_channel::run(sub_args.into_iter()).map_err(ExitMessage)?;
        return Ok(());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| ExitMessage(format!("failed to initialize Tokio runtime: {}", err)))?;
    run_with_watchtower(&runtime, run)
}

fn run_with_watchtower(
    runtime: &tokio::runtime::Runtime,
    start: impl AsyncFnOnce(TaskTrackerWithCancellation) -> Result<(), ExitMessage>,
) -> Result<(), ExitMessage> {
    let watchtower = WatchtowerShutdown {
        runtime,
        checks: TaskTrackerWithCancellation::new(),
    };
    runtime.block_on(start(watchtower.checks.clone()))
}

// The synchronous CKB client drives RPCs on this runtime. Drain only its watchtower
// workers outside block_on, even if startup returns early or unwinds before the
// node can shut down its other services.
struct WatchtowerShutdown<'a> {
    runtime: &'a tokio::runtime::Runtime,
    checks: TaskTrackerWithCancellation,
}

impl Drop for WatchtowerShutdown<'_> {
    fn drop(&mut self) {
        self.runtime.block_on(self.checks.close());
    }
}

async fn run(watchtower_checks: TaskTrackerWithCancellation) -> Result<(), ExitMessage> {
    // ractor will set "id" for each actor:
    // https://github.com/slawlor/ractor/blob/67d657e4cdcb8884a9ccc9b758704cbb447ac163/ractor/src/actor/mod.rs#L701
    // here we map it with the node prefix
    let node_formatter = format::debug_fn(|writer, field, value| {
        let prefix = if field.name() == "id" {
            let r = fnn::get_node_prefix();
            if !r.is_empty() {
                format!(" on {}", r)
            } else {
                "".to_string()
            }
        } else {
            "".to_string()
        };
        write!(writer, "{}: {:?}{}", field, value, prefix)
    })
    .delimited(", ");
    fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .pretty()
        .fmt_fields(node_formatter)
        .try_init()
        .map_err(|err| ExitMessage(format!("failed to initialize logger: {}", err)))?;

    info!(
        "Starting node with git version {} ({})",
        fnn::get_git_version(),
        fnn::get_git_commit_info()
    );

    let _span = info_span!("node", node = fnn::get_node_prefix()).entered();

    let config = Config::parse();

    if config.check_validate {
        let parsed_fiber_config = config
            .parsed_fiber()
            .ok_or(ExitMessage("fiber config must be set".to_string()))?;
        let store_path = parsed_fiber_config.base_dir().join("store");
        if !store_path.exists() {
            return Err(ExitMessage(format!(
                "store path does not exist: {}",
                store_path.display()
            )));
        }
        if let Err(err) = fnn::store::check_validate(&store_path) {
            eprintln!("db validate failed:\n{}", err);
            std::process::exit(1);
        } else {
            println!("db validate success");
            std::process::exit(0);
        }
    }

    if let Some(source_path) = &config.restore {
        info!("Starting manual restore process from: {:?}", source_path);

        let parsed_fiber_config = config
            .parsed_fiber()
            .ok_or(ExitMessage("fiber config must be set".to_string()))?;

        let ckb_config = config
            .ckb
            .clone()
            .ok_or_else(|| ExitMessage("ckb config must be set for restore process".to_string()))?;

        let ckb_key_path = ckb_config.base_dir().join("key");
        let fiber_key_path = parsed_fiber_config.base_dir().join("sk");
        let store_path = parsed_fiber_config.store_path();
        #[cfg(feature = "lsp")]
        let tenant_store_root = config.lsp.as_ref().map(|lsp| lsp.tenant_store_root());
        #[cfg(not(feature = "lsp"))]
        let tenant_store_root: Option<std::path::PathBuf> = None;

        restore(
            source_path,
            &store_path,
            &fiber_key_path,
            &ckb_key_path,
            tenant_store_root.as_deref(),
        )
        .map_err(|err| ExitMessage(format!("Failed to restore database: {}", err)))?;

        info!("Successfully restored database to {:?}.", store_path);
        info!("Channels may have been marked as 'Stale' for safety audit.");

        std::process::exit(0);
    }

    let parsed_fiber_config = config
        .parsed_fiber()
        .ok_or(ExitMessage("fiber config must be set".to_string()))?;

    // Derive store_path: prefer fiber config, fall back to base_dir/fiber/store
    let store_path = parsed_fiber_config.store_path();
    // Held until the process exits, after the store is closed, so that `fnn --restore` can't
    // move the store aside while this node may still be using it.
    std::mem::forget(lock_store(&store_path).map_err(|err| ExitMessage(err.to_string()))?);
    let raw_store = open_store_with_migration(
        store_path,
        parsed_fiber_config.store_sync_writes(),
        parsed_fiber_config.store_channel_cache_capacity(),
        Box::new(cli_confirm),
        Box::new(cli_progress),
    )
    .map_err(|err| ExitMessage(err.to_string()))?;
    info!("Store sync writes: {}", raw_store.sync_writes());

    if config.cch.is_some() || config.rpc.is_some() {
        let port = Arc::new(fnn::store::store_impl::StoreChangePort::default());
        let port_clone = port.clone();
        let mut store = raw_store;
        store.set_watcher(Arc::new(move |change| port_clone.send(change)));
        run_node(store, Some(port), config, watchtower_checks).await
    } else {
        run_node(raw_store, None, config, watchtower_checks).await
    }
}

async fn run_node(
    store: fnn::store::Store,
    store_change_port: Option<Arc<fnn::store::store_impl::StoreChangePort>>,
    config: Config,
    watchtower_checks: TaskTrackerWithCancellation,
) -> Result<(), ExitMessage> {
    let tracker = new_tokio_task_tracker();
    let token = new_tokio_cancellation_token();
    let root_actor = RootActor::start(tracker, token).await;

    #[cfg(debug_assertions)]
    let rpc_dev_module_commitment_txs = config.rpc.as_ref().and_then(|rpc_config| {
        if rpc_config.is_module_enabled("dev") {
            Some(Arc::new(RwLock::new(HashMap::new())))
        } else {
            None
        }
    });

    let signing_events = fnn::signing::SigningEvents::default();
    #[cfg(feature = "lsp")]
    let mut tenant_runtime_factory = None;
    #[allow(unused_variables)]
    let (network_actor, ckb_chain_actor, network_graph, store_actor) = match config.fiber.clone() {
        Some(fiber_config) => {
            #[cfg(feature = "lsp")]
            let lsp_enabled = config.lsp.is_some();
            #[cfg(not(feature = "lsp"))]
            let lsp_enabled = false;
            validate_watchtower_config(&fiber_config, lsp_enabled)?;

            // TODO: this is not a super user friendly error message which has actionable information
            // for the user to fix the error and start the node.
            let ckb_config = config.ckb.clone().ok_or_else(|| {
                ExitMessage(
                    "service fiber requires service ckb which is not enabled in the config file"
                        .to_string(),
                )
            })?;
            let node_public_key = fiber_config.public_key();

            let chain = fiber_config.chain.as_str();
            let chain_spec = ChainSpec::load_from(&match chain {
                "mainnet" => Resource::bundled("specs/mainnet.toml".to_string()),
                "testnet" => Resource::bundled("specs/testnet.toml".to_string()),
                path => Resource::file_system(Path::new(&config.base_dir).join(path)),
            })
            .map_err(|err| ExitMessage(format!("failed to load chain spec: {}", err)))?;
            let genesis_block = chain_spec.build_genesis().map_err(|err| {
                ExitMessage(format!("failed to build ckb genesis block: {}", err))
            })?;

            init_chain_hash(genesis_block.hash().into());
            let type_id_resolver = TypeIDResolver::new(ckb_config.rpc_url.clone());
            try_init_contracts_context(
                genesis_block,
                fiber_config.scripts.clone(),
                ckb_config.udt_whitelist.clone().unwrap_or_default(),
                Some(type_id_resolver),
            )
            .await
            .map_err(|err| ExitMessage(format!("failed to init contracts context: {}", err)))?;

            let ckb_chain_actor = Actor::spawn_linked(
                Some("ckb".to_string()),
                CkbChainActor {},
                ckb_config.clone(),
                root_actor.get_cell(),
            )
            .await
            .map_err(|err| ExitMessage(format!("failed to start ckb actor: {}", err)))?
            .0;

            let sweeper_actor = if ckb_config.sweeper_enabled {
                let sweeper_actor = Actor::spawn_linked(
                    Some("sweeper".to_string()),
                    SweeperActor::new(store.clone()),
                    ckb_config.clone(),
                    root_actor.get_cell(),
                )
                .await
                .map_err(|err| ExitMessage(format!("failed to start sweeper actor: {}", err)))?
                .0;

                let tick_secs = ckb_config.sweeper_bump_interval_seconds.clamp(1, 15);
                sweeper_actor
                    .send_interval(Duration::from_secs(tick_secs), || SweeperMessage::SweepTick);
                let _ = ckb_chain_actor
                    .send_message(CkbChainMessage::SetSweeper(sweeper_actor.clone()));
                Some(sweeper_actor)
            } else {
                None
            };

            const CHANNEL_SIZE: usize = 4000;
            let (event_sender, mut event_receiver) = mpsc::channel(CHANNEL_SIZE);

            let network_graph = Arc::new(RwLock::new(NetworkGraph::new(
                store.clone(),
                fnn::fiber::types::pubkey_from_tentacle(node_public_key.clone()),
                fiber_config.announce_private_addr(),
            )));

            // we use the default funding lock script as the shutdown script for the network actor
            let default_shutdown_script = ckb_config
                .get_default_funding_lock_script()
                .expect("get default funding lock script should be ok");

            info!("Starting fiber");

            let backup_path = fiber_config.base_dir().join("backups");
            let ckb_key_path = ckb_config.base_dir().join("key");
            let fiber_key_path = fiber_config.base_dir().join("sk");
            #[cfg(feature = "lsp")]
            let tenant_store_root = config.lsp.as_ref().map(|lsp| lsp.tenant_store_root());
            #[cfg(not(feature = "lsp"))]
            let tenant_store_root = None;
            let store_actor = Actor::spawn_linked(
                Some("store_actor".to_string()),
                StoreActor {
                    _phantom: std::marker::PhantomData,
                },
                StoreActorInitializationParameter {
                    store: store.clone(),
                    backup_path,
                    ckb_key_path,
                    fiber_key_path,
                    tenant_store_root,
                    backup_interval_hours: 24,
                },
                root_actor.get_cell(),
            )
            .await
            .map_err(|err| ExitMessage(format!("failed to start store actor: {}", err)))?
            .0;

            let watchtower_client = if let Some(url) =
                fiber_config.standalone_watchtower_rpc_url.clone()
            {
                let mut client_builder = HttpClientBuilder::default();

                if let Some(token) = fiber_config.standalone_watchtower_token.as_ref() {
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        "Authorization",
                        HeaderValue::from_str(&format!("Bearer {}", token)).map_err(|err| {
                            ExitMessage(format!("failed to create watchtower rpc client: {err:?}"))
                        })?,
                    );
                    client_builder = client_builder.set_headers(headers);
                } else {
                    tracing::debug!(
                        "create watchtower rpc client without standalone_watchtower_token"
                    );
                }

                let watchtower_client = client_builder.build(url).map_err(|err| {
                    ExitMessage(format!("failed to create watchtower rpc client: {}", err))
                })?;
                Some(watchtower_client)
            } else {
                None
            };

            // Start built-in watchtower before network so channel monitoring is ready
            // when early network events arrive.
            let watchtower_actor = if fiber_config.disable_built_in_watchtower.unwrap_or_default() {
                None
            } else {
                let mut watchtower = WatchtowerActor::new(store.clone())
                    .with_check_tasks(watchtower_checks.clone())
                    .with_signing_events(signing_events.clone());
                if let Some(sweeper_actor) = sweeper_actor.clone() {
                    watchtower = watchtower.with_sweeper(sweeper_actor, Arc::new(store.clone()));
                }
                let watchtower_actor = Actor::spawn_linked(
                    Some("watchtower".to_string()),
                    watchtower,
                    ckb_config.clone(),
                    root_actor.get_cell(),
                )
                .await
                .map_err(|err| ExitMessage(format!("failed to start watchtower actor: {}", err)))?
                .0;

                watchtower_actor.send_interval(
                    Duration::from_secs(
                        fiber_config
                            .watchtower_check_interval_seconds
                            .unwrap_or(DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECONDS),
                    ),
                    || WatchtowerMessage::PeriodicCheck,
                );
                Some(watchtower_actor)
            };

            let chain_client = CkbRpcClient::new(&ckb_config);
            let network_actor: ActorRef<NetworkActorMessage> = start_network(
                signing_events.channels(None),
                fiber_config.clone(),
                chain_client.clone(),
                ckb_chain_actor.clone(),
                event_sender,
                new_tokio_task_tracker(),
                root_actor.get_cell(),
                store.clone(),
                Some(store_actor.clone()),
                network_graph.clone(),
                default_shutdown_script.clone(),
            )
            .await;

            #[cfg(feature = "lsp")]
            if let Some(lsp_config) = config.lsp.clone() {
                tenant_runtime_factory = Some(Arc::new(FiberTenantRuntimeFactory::new(
                    signing_events.clone(),
                    lsp_config,
                    fiber_config.clone(),
                    chain_client,
                    ckb_chain_actor.clone(),
                    network_actor.clone(),
                    store.clone(),
                    root_actor.get_cell(),
                    default_shutdown_script,
                )));
            }

            #[cfg(feature = "metrics")]
            if let Some(addr) = fiber_config.metrics_addr.as_ref() {
                if let Err(e) = fnn::metrics::start_metrics(addr) {
                    tracing::error!("Failed to start metrics server: {}", e);
                }
            }

            #[cfg(debug_assertions)]
            let rpc_dev_module_commitment_txs_clone = rpc_dev_module_commitment_txs.clone();
            new_tokio_task_tracker().spawn(async move {
                let token = new_tokio_cancellation_token();
                loop {
                    select! {
                        event = event_receiver.recv() => {
                            match event {
                                None => {
                                    trace!("Event receiver completed, stopping event processing service");
                                    break;
                                }
                                Some(event) => {
                                    // we may forward more events to the rpc dev module in the future for
                                    // integration testing for now, we only forward RemoteCommitmentSigned events,
                                    // which are used for submitting outdated commitment transactions
                                    #[cfg(debug_assertions)]
                                    if let Some(rpc_dev_module_commitment_txs) = rpc_dev_module_commitment_txs_clone.as_ref() {
                                        if let NetworkServiceEvent::RemoteCommitmentSigned(_, channel_id, commitment_tx, _) = event.clone() {
                                            match get_cell_deps(
                                                vec![Contract::FundingLock],
                                                &commitment_tx.outputs().get(0).unwrap().type_().to_opt(),
                                            ).await {
                                                Ok(cell_deps) => {
                                                    let commitment_tx = commitment_tx
                                                    .as_advanced_builder()
                                                    .cell_deps(cell_deps)
                                                    .build();

                                                let lock_args = commitment_tx.outputs().get(0).unwrap().lock().args().raw_data();
                                                let version = u64::from_be_bytes(lock_args[28..36].try_into().unwrap());
                                                rpc_dev_module_commitment_txs.write().await.insert((channel_id, version), commitment_tx);
                                                },
                                                Err(err) => {
                                                    error!("Failed to get cell deps for commitment tx: {}", err);
                                                }
                                            }
                                        }
                                    }
                                    if let Some(watchtower_client) = watchtower_client.as_ref() {
                                        if let Err(err) =
                                            forward_event_to_client(event.clone(), watchtower_client)
                                                .await
                                        {
                                            error!(
                                                "Failed to forward event to standalone watchtower: {}",
                                                err
                                            );
                                        }
                                    }
                                    if let Some(watchtower_actor) = watchtower_actor.as_ref() {
                                        forward_event_to_actor(event, watchtower_actor);
                                    }
                                }
                            }
                        }
                        _ = token.cancelled() => {
                            debug!("Cancellation received, stopping event processing service");
                            break;
                        }
                    }
                }
                debug!("Event processing service exited");
            });

            (
                Some(network_actor),
                Some(ckb_chain_actor),
                Some(network_graph),
                Some(store_actor),
            )
        }
        None => (None, None, None, None),
    };

    #[cfg(not(feature = "lsp"))]
    if config.lsp.is_some() {
        return ExitMessage::err(
            "this binary was built without the `lsp` feature, but the config requests it"
                .to_string(),
        );
    }
    #[cfg(feature = "lsp")]
    let lsp_actor = match (
        config.lsp.clone(),
        network_actor.as_ref(),
        tenant_runtime_factory,
    ) {
        (Some(lsp_config), Some(public_network_actor), Some(runtime_factory)) => {
            let public_fiber_config = config
                .fiber
                .as_ref()
                .expect("running network actor has Fiber config");
            let public_node_id =
                fnn::fiber::types::pubkey_from_tentacle(public_fiber_config.public_key());
            let public_key_pair =
                public_fiber_config
                    .read_or_generate_secret_key()
                    .map_err(|error| {
                        ExitMessage(format!("failed to read Public T signing key: {error}"))
                    })?;
            let signing_key =
                Privkey::try_from_slice(public_key_pair.as_ref()).map_err(|error| {
                    ExitMessage(format!("failed to decode Public T signing key: {error}"))
                })?;
            let token_issuer = match (
                config
                    .rpc
                    .as_ref()
                    .and_then(|rpc| rpc.biscuit_private_key_path.as_deref()),
                config
                    .rpc
                    .as_ref()
                    .and_then(|rpc| rpc.biscuit_public_key.as_deref()),
            ) {
                (Some(path), Some(public_key)) => BiscuitTokenIssuer::from_private_key_file(
                    path, public_key,
                )
                .map_err(|error| {
                    ExitMessage(format!("failed to configure Biscuit token issuer: {error}"))
                })?,
                _ => {
                    return ExitMessage::err(
                        "LSP service requires rpc.biscuit_public_key and rpc.biscuit_private_key_path to issue tenant access tokens"
                            .to_string(),
                    );
                }
            };
            info!("Starting multi-tenant LSP service");
            let lsp_actor = Actor::spawn_linked(
                Some("lsp service".to_string()),
                LspService,
                LspServiceArgs {
                    config: lsp_config,
                    public_node_id,
                    public_network_actor: public_network_actor.clone(),
                    store: store.namespaced(NodeNamespace::lsp_metadata()),
                    runtime_factory,
                    signing_key,
                    token_issuer,
                    watchtower_store: store.clone(),
                    signing_events: signing_events.clone(),
                },
                root_actor.get_cell(),
            )
            .await
            .map_err(|err| ExitMessage(format!("failed to start LSP service: {err}")))?
            .0;
            public_network_actor
                .send_message(NetworkActorMessage::new_command(
                    PublicNetworkCommand::SetDeliveryPort(fnn::lsp::LspDeliveryPort::new(
                        lsp_actor.clone(),
                        store.clone(),
                    )),
                ))
                .map_err(|error| {
                    ExitMessage(format!("failed to attach LSP service to Public T: {error}"))
                })?;
            Some(lsp_actor)
        }
        (Some(_), None, _) => {
            return ExitMessage::err(
                "LSP service requires the Fiber service to be enabled".to_string(),
            );
        }
        (Some(_), Some(_), None) => {
            return ExitMessage::err("LSP tenant runtime factory is unavailable".to_string());
        }
        (None, _, _) => None,
    };
    // Without the feature nothing can be installed as the delivery port; the type
    // makes that unrepresentable instead of silently passing a handle around.
    #[cfg(not(feature = "lsp"))]
    let lsp_actor = None;
    if lsp_actor.is_none()
        && config
            .rpc
            .as_ref()
            .is_some_and(|rpc| rpc.biscuit_private_key_path.is_some())
    {
        return ExitMessage::err(
            "rpc.biscuit_private_key_path requires the LSP service".to_string(),
        );
    }

    let cch_currency = config
        .parsed_fiber()
        .map(|fc| fc.currency())
        .unwrap_or_default();
    let cch_actor = match config.cch {
        Some(cch_config) => {
            // CCH can run either:
            // 1. In-process with a co-located Fiber node (network_actor is Some)
            // 2. As a separate service connecting to Fiber via RPC (fiber_rpc_url is configured)
            if network_actor.is_none() && cch_config.fiber_rpc_url.is_none() {
                return ExitMessage::err(
                    "CCH requires either a running Fiber service or a configured fiber_rpc_url"
                        .to_string(),
                );
            }

            // In standalone mode (no Fiber service) the contracts context is never
            // initialized, so the wrapped BTC type script must be supplied via config.
            if network_actor.is_none() {
                cch_config.validate_standalone().map_err(ExitMessage)?;
            }

            info!("Starting cch");
            let ignore_startup_failure = cch_config.ignore_startup_failure;

            let node_keypair =
                if let Some(fiber_config) = config.fiber.as_ref() {
                    Some(fiber_config.read_or_generate_secret_key().map_err(|err| {
                        ExitMessage(format!("failed to read secret key: {}", err))
                    })?)
                } else {
                    None
                };

            match Actor::spawn_linked(
                Some("cch actor".to_string()),
                CchActor::default(),
                CchArgs {
                    config: cch_config,
                    tracker: new_tokio_task_tracker(),
                    token: new_tokio_cancellation_token(),
                    network_actor: network_actor.clone(),
                    currency: cch_currency,
                    store: store.clone(),
                    node_keypair,
                },
                root_actor.get_cell(),
            )
            .await
            {
                Err(err) => {
                    if ignore_startup_failure {
                        info!("Cross-chain service failed to start and is ignored by the config option ignore_startup_failure: {}", err);
                        None
                    } else {
                        return ExitMessage::err(format!(
                            "cross-chain service failed to start: {}",
                            err
                        ));
                    }
                }
                Ok((actor, _handle)) => {
                    // In-process mode: subscribe CCH actor to store change port for change notifications
                    if network_actor.is_some() {
                        if let Some(ref port) = store_change_port {
                            port.subscribe(actor.clone());
                        }
                    }
                    // In separate service mode, the WebSocket subscription is set up in the actor's pre_start

                    info!("cch started successfully ...");
                    Some(actor)
                }
            }
        }
        _ => None,
    };

    // Start rpc service
    let rpc_server_handle = match config.rpc {
        Some(rpc_config) => {
            match start_rpc(
                rpc_config,
                config.ckb,
                config.fiber,
                network_actor,
                cch_actor,
                lsp_actor,
                store,
                store_actor,
                network_graph,
                root_actor.get_cell(),
                store_change_port,
                signing_events,
                #[cfg(debug_assertions)]
                ckb_chain_actor,
                #[cfg(debug_assertions)]
                rpc_dev_module_commitment_txs,
            )
            .await
            {
                Ok(handle) => Some(handle),
                Err(err) => {
                    return ExitMessage::err(format!("rpc server failed to start: {}", err));
                }
            }
        }
        _ => None,
    };

    signal_listener().await;
    let mut result = Ok(());
    if let Some(server) = rpc_server_handle {
        result = server
            .handle
            .stop()
            .map_err(|err| ExitMessage(format!("failed to stop rpc server: {}", err)));
        if result.is_ok() {
            server.handle.stopped().await;
        }
    }
    tokio::join!(
        watchtower_checks.close(),
        cancel_tasks_and_wait_for_completion()
    );
    result
}

fn forward_event_to_actor(
    event: NetworkServiceEvent,
    watchtower_actor: &ActorRef<WatchtowerMessage>,
) {
    match event {
        NetworkServiceEvent::RemoteTxComplete(
            _peer_id,
            channel_id,
            funding_udt_type_script,
            keys,
            remote_settlement_data,
            channel_features,
        ) => {
            watchtower_actor
                .send_message(WatchtowerMessage::CreateChannel(
                    channel_id,
                    funding_udt_type_script,
                    keys,
                    remote_settlement_data,
                    channel_features,
                ))
                .expect(ASSUME_WATCHTOWER_ACTOR_ALIVE);
        }
        NetworkServiceEvent::ChannelClosed(_, channel_id, _)
        | NetworkServiceEvent::ChannelAbandon(channel_id)
        | NetworkServiceEvent::ChannelFundingAborted(channel_id) => {
            watchtower_actor
                .send_message(WatchtowerMessage::RemoveChannel(channel_id))
                .expect(ASSUME_WATCHTOWER_ACTOR_ALIVE);
        }
        NetworkServiceEvent::RevokeAndAckReceived(
            _peer_id,
            channel_id,
            revocation_data,
            settlement_data,
        ) => {
            watchtower_actor
                .send_message(WatchtowerMessage::UpdateRevocation(
                    channel_id,
                    revocation_data,
                    settlement_data,
                ))
                .expect(ASSUME_WATCHTOWER_ACTOR_ALIVE);
        }
        NetworkServiceEvent::RemoteCommitmentSigned(
            _peer_id,
            channel_id,
            _commitment_tx,
            settlement_data,
        ) => {
            watchtower_actor
                .send_message(WatchtowerMessage::UpdateLocalSettlement(
                    channel_id,
                    settlement_data,
                ))
                .expect(ASSUME_WATCHTOWER_ACTOR_ALIVE);
        }
        NetworkServiceEvent::LocalCommitmentSigned(channel_id, number, settlement_data) => {
            watchtower_actor
                .send_message(WatchtowerMessage::UpdatePendingRemoteSettlement(
                    channel_id,
                    number,
                    settlement_data,
                ))
                .expect(ASSUME_WATCHTOWER_ACTOR_ALIVE);
        }
        NetworkServiceEvent::PreimageCreated(payment_hash, preimage) => {
            // ignore, the store of channel actor already has stored the preimage
            watchtower_actor
                .send_message(WatchtowerMessage::CreatePreimage(payment_hash, preimage))
                .expect(ASSUME_WATCHTOWER_ACTOR_ALIVE);
        }
        NetworkServiceEvent::PreimageRemoved(payment_hash) => {
            watchtower_actor
                .send_message(WatchtowerMessage::RemovePreimage(payment_hash))
                .expect(ASSUME_WATCHTOWER_ACTOR_ALIVE);
        }
        _ => {
            // ignore other non-watchtower related events
        }
    }
}

#[cfg(target_family = "unix")]
async fn signal_listener() {
    use tokio::signal::unix::{signal, SignalKind};
    // SIGTERM is commonly sent for graceful shutdown of applications,
    // followed by 30 seconds of grace time, then a SIGKILL.
    let mut sigterm = signal(SignalKind::terminate()).expect("listen for SIGTERM");
    // SIGINT is usually sent due to ctrl-c in the terminal.
    let mut sigint = signal(SignalKind::interrupt()).expect("listen for SIGINT");

    tokio::select! {
        _ = sigterm.recv() => info!("SIGTERM received, shutting down"),
        _ = sigint.recv() => info!("SIGINT received, shutting down"),
    };
}

#[cfg(not(target_family = "unix"))]
async fn signal_listener() {
    tokio::signal::ctrl_c()
        .await
        .expect("listen for Ctrl-c signal");
    tracing::info!("Ctrl-c received, shutting down");
}

#[cfg(test)]
mod tests;
