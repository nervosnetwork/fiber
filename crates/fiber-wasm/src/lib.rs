#![cfg(target_arch = "wasm32")]
use std::{
    str::FromStr,
    sync::{Arc, OnceLock, atomic::AtomicU8},
};

use api::{FIBER_WASM, WrappedFiberWasm};
use ckb_chain_spec::ChainSpec;
use ckb_resource::Resource;
use fnn::fiber::network::init_chain_hash;
use fnn::store::{MigrationPlan, MigrationProgress};
use fnn::{
    Config,
    actors::RootActor,
    ckb::{
        CkbChainActor, CkbChainMessage, SweeperActor, SweeperMessage,
        client::CkbRpcClient,
        contracts::{TypeIDResolver, try_init_contracts_context},
    },
    event_handler::{ExitMessage, forward_event_to_client},
    fiber::{KeyPair, graph::NetworkGraph},
    rpc::{
        channel::ChannelRpcServerImpl, graph::GraphRpcServerImpl, info::InfoRpcServerImpl,
        invoice::InvoiceRpcServerImpl, payment::PaymentRpcServerImpl, peer::PeerRpcServerImpl,
    },
    start_network,
    store::{Store, open_store_with_migration},
    tasks::{
        cancel_tasks_and_wait_for_completion, new_tokio_cancellation_token, new_tokio_task_tracker,
    },
};
use jsonrpsee::wasm_client::WasmClientBuilder;
use ractor::{Actor, ActorRef};
use secp256k1::{SECP256K1, SecretKey};
use tokio::{
    select,
    sync::{RwLock, mpsc},
};
use tracing::{debug, error, info, trace};
use wasm_bindgen::{JsValue, prelude::wasm_bindgen};

pub mod api;

/// Convert an [`ExitMessage`] to a [`JsValue`].
fn exit_to_js(e: ExitMessage) -> JsValue {
    JsValue::from_str(&e.0)
}

/// Convenience: create an `Err(JsValue)` from a string message.
fn js_err(msg: String) -> Result<(), JsValue> {
    Err(JsValue::from_str(&msg))
}

const FIBER_STATE_BEFORE_STARTING: u8 = 0;
const FIBER_STATE_STARTED: u8 = 1;
const FIBER_STATE_PANICKED: u8 = 2;
const FIBER_STATE_STOPPING: u8 = 3;
const FIBER_STATE_STOPPED: u8 = 4;

fn wasm_confirm(plan: MigrationPlan) -> bool {
    tracing::info!("{}", plan.message);
    // In WASM/browser context, auto-confirm migrations.
    // The browser user has already chosen to open the app.
    true
}

fn wasm_progress(progress: MigrationProgress) {
    tracing::info!(
        "[{}/{}] {}",
        progress.current_step,
        progress.total_steps,
        progress.message
    );
}

static FIBER_STATE: AtomicU8 = AtomicU8::new(FIBER_STATE_BEFORE_STARTING);
static ROOT_ACTOR: OnceLock<ActorRef<String>> = OnceLock::new();
static STORE: OnceLock<Store> = OnceLock::new();
pub(crate) fn check_state() -> Result<(), JsValue> {
    match FIBER_STATE.load(std::sync::atomic::Ordering::SeqCst) {
        FIBER_STATE_BEFORE_STARTING => js_err("Fiber not started!".to_string()),
        FIBER_STATE_STARTED => Ok(()),
        FIBER_STATE_PANICKED => js_err("Fiber panicked, please refresh page".to_string()),
        FIBER_STATE_STOPPING | FIBER_STATE_STOPPED => {
            js_err("Fiber is stopping or stopped".to_string())
        }
        s => js_err(format!("Invalid FIBER_STATE: {}", s)),
    }
}

/// Archive selected V1 channels before starting Fiber in the browser.
///
/// Call this before `fiber()`: the browser database is opened without the
/// migration, the selected V1 records are archived, and the database channel is
/// left open for the subsequent `fiber()` call to run the normal migration.
/// This does not close funding transactions or recover funds.
///
/// This is an advanced entry point for a custom worker. The worker must call
/// `set_shared_array` before this function and then call `fiber()`. The bundled
/// `fiber-js` worker currently calls `fiber()` directly and does not expose this
/// pre-migration step.
#[wasm_bindgen]
pub fn archive_v1_channels(
    config: &str,
    database_prefix: Option<String>,
    channel_ids: Vec<String>,
    apply: bool,
) -> Result<JsValue, JsValue> {
    let config = Config::parse_from_str(config, database_prefix);
    let fiber_config = config
        .fiber
        .as_ref()
        .ok_or_else(|| JsValue::from_str("fiber config is required but absent"))?;
    let store_path = fiber_config.store_path();
    let channel_ids = channel_ids
        .iter()
        .map(|id| {
            id.parse::<fnn::fiber_types::Hash256>()
                .map_err(|error| JsValue::from_str(&format!("invalid channel id {id:?}: {error}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let summaries = fnn::store::archive_v1_channels(&store_path, &channel_ids, apply)
        .map_err(|error| JsValue::from_str(&error))?;
    // Keep the browser DB channel open for the following fiber()/migration call.
    serde_wasm_bindgen::to_value(&summaries)
        .map_err(|error| JsValue::from_str(&format!("failed to encode summary: {error}")))
}

#[wasm_bindgen]
pub async fn fiber(
    config: &str,
    log_level: &str,
    spec: Option<String>,
    fiber_key_pair: Option<Vec<u8>>,
    ckb_secret_key: Option<Vec<u8>>,
    database_prefix: Option<String>,
) -> Result<(), JsValue> {
    std::panic::set_hook(Box::new(|info| {
        console_error_panic_hook::hook(info);
        FIBER_STATE.store(FIBER_STATE_PANICKED, std::sync::atomic::Ordering::SeqCst);
        ROOT_ACTOR
            .get()
            .unwrap()
            .stop(Some("Fiber panicked".to_string()));
    }));
    wasm_logger::init(wasm_logger::Config::new(
        tracing::log::Level::from_str(log_level).expect("Bad log level"),
    ));

    info!(
        "Starting node with git version {} ({})",
        fnn::get_git_version(),
        fnn::get_git_commit_info()
    );
    info!("Database prefix: {:?}", database_prefix);
    let mut config = Config::parse_from_str(config, database_prefix);
    let fiber_key_pair = match fiber_key_pair.map(|value| KeyPair::try_from(&value[..]).unwrap()) {
        Some(v) => v,
        None => {
            tracing::warn!("Fiber KeyPair not provided, generating a random one..");
            KeyPair::generate_random_key()
        }
    };
    if let Some(ref mut value) = config.fiber {
        value.wasm_key_pair = Some(fiber_key_pair)
    }
    let ckb_secret_key =
        match ckb_secret_key.map(|value| SecretKey::from_slice(&value[..]).unwrap()) {
            Some(v) => v,
            None => {
                tracing::warn!("Ckb SecretKey not provided, generating a random one..");
                let mut rng = secp256k1::rand::thread_rng();
                SECP256K1.generate_keypair(&mut rng).0
            }
        };
    if let Some(ref mut value) = config.ckb {
        value.wasm_secret_key = Some(ckb_secret_key);
    }
    let fiber_config = config.fiber.as_ref().ok_or_else(|| {
        exit_to_js(ExitMessage(
            "fiber config is required but absent".to_string(),
        ))
    })?;
    let store_path = fiber_config.store_path();

    // The browser store has no sync setting.
    let store = open_store_with_migration(
        store_path,
        false,
        fiber_config.store_channel_cache_capacity(),
        Box::new(wasm_confirm),
        Box::new(wasm_progress),
    )
    .map_err(|err| exit_to_js(ExitMessage(err.to_string())))?;
    debug!("Store initialized");
    STORE.set(store.clone()).expect("Store already initialized");
    let tracker = new_tokio_task_tracker();
    let token = new_tokio_cancellation_token();
    let root_actor = RootActor::start(tracker, token).await;
    ROOT_ACTOR.set(root_actor.clone()).unwrap();

    #[allow(unused_variables)]
    let (network_actor, ckb_chain_actor, network_graph) = match config.fiber.clone() {
        Some(fiber_config) => {
            // TODO: this is not a super user friendly error message which has actionable information
            // for the user to fix the error and start the node.
            let ckb_config = config.ckb.clone().ok_or_else(|| {
                exit_to_js(ExitMessage(
                    "service fiber requires service ckb which is not enabled in the config file"
                        .to_string(),
                ))
            })?;
            let node_public_key = fiber_config.public_key();

            let chain = fiber_config.chain.as_str();
            let chain_spec = ChainSpec::load_from(&match chain {
                "mainnet" => Resource::bundled("specs/mainnet.toml".to_string()),
                "testnet" => Resource::bundled("specs/testnet.toml".to_string()),
                path => Resource::raw(
                    spec.expect("spec must be provided if chain is not mainnet nor testnet"),
                ),
            })
            .map_err(|err| {
                exit_to_js(ExitMessage(format!("failed to load chain spec: {}", err)))
            })?;
            let genesis_block = chain_spec.build_genesis().map_err(|err| {
                exit_to_js(ExitMessage(format!(
                    "failed to build ckb genesis block: {}",
                    err
                )))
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
            .map_err(|err| {
                exit_to_js(ExitMessage(format!(
                    "failed to init contracts context: {}",
                    err
                )))
            })?;

            let ckb_chain_actor = Actor::spawn_linked(
                Some("ckb".to_string()),
                CkbChainActor {},
                ckb_config.clone(),
                root_actor.get_cell(),
            )
            .await
            .map_err(|err| exit_to_js(ExitMessage(format!("failed to start ckb actor: {}", err))))?
            .0;

            if ckb_config.sweeper_enabled {
                let sweeper_actor = Actor::spawn_linked(
                    Some("sweeper".to_string()),
                    SweeperActor::new(store.clone()),
                    ckb_config.clone(),
                    root_actor.get_cell(),
                )
                .await
                .map_err(|err| {
                    exit_to_js(ExitMessage(format!(
                        "failed to start sweeper actor: {}",
                        err
                    )))
                })?
                .0;
                let tick_secs = ckb_config.sweeper_bump_interval_seconds.clamp(1, 15);
                sweeper_actor
                    .send_interval(ractor::concurrency::Duration::from_secs(tick_secs), || {
                        SweeperMessage::SweepTick
                    });
                let _ = ckb_chain_actor.send_message(CkbChainMessage::SetSweeper(sweeper_actor));
            }

            let chain_client = CkbRpcClient::new(&ckb_config);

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
            let network_actor = start_network(
                Default::default(),
                fiber_config.clone(),
                chain_client,
                ckb_chain_actor.clone(),
                event_sender,
                new_tokio_task_tracker(),
                root_actor.get_cell(),
                store.clone(),
                None,
                network_graph.clone(),
                default_shutdown_script,
            )
            .await;

            if fiber_config.standalone_watchtower_rpc_url.is_none()
                && fiber_config.disable_built_in_watchtower.unwrap_or_default()
            {
                return js_err(
                    "fiber config requires standalone watchtower rpc url or built-in watchtower to be enabled"
                        .to_string(),
                );
            }

            let watchtower_client = if let Some(url) = fiber_config.standalone_watchtower_rpc_url {
                let watchtower_client =
                    WasmClientBuilder::default()
                        .build(url)
                        .await
                        .map_err(|err| {
                            exit_to_js(ExitMessage(format!(
                                "failed to create watchtower rpc client: {}",
                                err
                            )))
                        })?;
                Some(watchtower_client)
            } else {
                None
            };

            fnn::tasks::spawn(async move {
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
                                    if let Some(watchtower_client) = watchtower_client.as_ref()
                                        && let Err(err) = forward_event_to_client(
                                            event.clone(),
                                            watchtower_client,
                                        )
                                        .await
                                    {
                                        error!(
                                            "Failed to forward event to standalone watchtower: {}",
                                            err
                                        );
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
            )
        }
        None => (None, None, None),
    };
    debug!("Network actor is_none = {}", network_actor.is_none());
    let network_actor = network_actor.unwrap();
    let network_graph = network_graph.unwrap();
    if FIBER_WASM
        .set(WrappedFiberWasm {
            channel: ChannelRpcServerImpl::new(network_actor.clone(), store.clone()),
            graph: GraphRpcServerImpl::new(network_graph.clone(), store.clone()),
            info: InfoRpcServerImpl::new(network_actor.clone(), config.ckb.unwrap_or_default()),
            invoice: InvoiceRpcServerImpl::new(
                store.clone(),
                Some(network_actor.clone()),
                config.fiber,
            ),
            payment: PaymentRpcServerImpl::new(network_actor.clone(), store.clone()),
            peer: PeerRpcServerImpl::new(network_actor.clone()),
        })
        .is_err()
    {
        panic!("FIBER_WASM is already set!");
    } else {
        debug!("WrappedFiberWasm set");
    }
    FIBER_STATE.store(FIBER_STATE_STARTED, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Stop actors and background writes before asking the database worker to close.
/// The JS wrapper also waits for the database worker's completion acknowledgement.
#[wasm_bindgen]
pub async fn stop() -> Result<(), JsValue> {
    // A panicked WASM instance cannot guarantee a clean shutdown. On this error,
    // the JS wrapper still terminates both workers and rejects pending commands.
    check_state()?;
    FIBER_STATE.store(FIBER_STATE_STOPPING, std::sync::atomic::Ordering::SeqCst);
    ROOT_ACTOR
        .get()
        .ok_or_else(|| JsValue::from_str("Root actor not initialized"))?
        .stop_and_wait(Some("Fiber stopped".to_string()), None)
        .await
        .map_err(|err| JsValue::from_str(&format!("Failed to stop Fiber actors: {err}")))?;
    cancel_tasks_and_wait_for_completion().await;
    STORE
        .get()
        .ok_or_else(|| JsValue::from_str("Store not initialized"))?
        .clone()
        .shutdown();
    // A panic in an actor or a background task must not turn into a successful
    // stop merely because the task tracker has finished waiting for it.
    FIBER_STATE
        .compare_exchange(
            FIBER_STATE_STOPPING,
            FIBER_STATE_STOPPED,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .map_err(|_| JsValue::from_str("Fiber panicked during shutdown"))?;
    Ok(())
}
