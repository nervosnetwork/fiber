use std::time::Duration;

use fnn::fiber_types::Hash256;
use fnn::watchtower::WatchtowerMessage;
use fnn::{ExitMessage, FiberConfig, NetworkServiceEvent};
use ractor::{Actor, ActorProcessingErr, ActorRef};
use tokio::runtime::{Builder, Handle};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};

use super::{forward_event_to_actor, run_with_watchtower, validate_watchtower_config};

#[test]
fn startup_error_drains_running_watchtower_check_before_returning() {
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (finished, mut finished_rx) = oneshot::channel();
    let result = run_with_watchtower(&runtime, async |checks| {
        let (started, started_rx) = oneshot::channel();
        checks.spawn_blocking(move |cancel| {
            started.send(()).unwrap();
            // Like the synchronous CKB SDK, this worker needs Tokio's timer
            // driver even after the node has decided to exit.
            Handle::current().block_on(async {
                timeout(Duration::from_secs(5), cancel.cancelled())
                    .await
                    .unwrap();
                sleep(Duration::from_millis(1)).await;
            });
            finished.send(()).unwrap();
        });
        started_rx.await.unwrap();
        Err(ExitMessage("late startup failure".into()))
    });
    assert_eq!(result.unwrap_err().0, "late startup failure");
    finished_rx
        .try_recv()
        .expect("worker must finish before returning the error");
}

#[test]
fn queued_watchtower_check_skips_work_after_shutdown() {
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (release, gate) = oneshot::channel();
    let (started, ready) = oneshot::channel();
    let blocker = runtime.spawn_blocking(move || {
        started.send(()).unwrap();
        gate.blocking_recv().unwrap();
    });
    ready.blocking_recv().unwrap();
    let checks = fnn::tasks::TaskTrackerWithCancellation::new();
    runtime.block_on(async {
        let queued = checks.spawn_blocking(|_| panic!("queued check started after shutdown"));
        timeout(Duration::from_secs(5), checks.close())
            .await
            .expect("queued work must not delay close");
        release.send(()).unwrap();
        blocker.await.unwrap();
        queued.await.unwrap();
    });
}

#[test]
fn validate_watchtower_config_rejects_lsp_with_disabled_built_in_watchtower() {
    let mut lsp_with_disabled_and_standalone = FiberConfig::default();
    lsp_with_disabled_and_standalone.disable_built_in_watchtower = Some(true);
    lsp_with_disabled_and_standalone.standalone_watchtower_rpc_url =
        Some("http://127.0.0.1:8227".to_string());
    let err = validate_watchtower_config(&lsp_with_disabled_and_standalone, true)
        .expect_err("LSP must reject disable_built_in_watchtower: true even with standalone URL");
    assert!(
        err.0.contains("LSP") && err.0.contains("built-in watchtower"),
        "unexpected error message: {}",
        err.0
    );

    let mut lsp_with_disabled_only = FiberConfig::default();
    lsp_with_disabled_only.disable_built_in_watchtower = Some(true);
    assert!(validate_watchtower_config(&lsp_with_disabled_only, true).is_err());

    // LSP with built-in watchtower enabled succeeds (with or without standalone URL).
    let lsp_default = FiberConfig::default();
    assert!(validate_watchtower_config(&lsp_default, true).is_ok());

    let mut lsp_explicit_enabled = FiberConfig::default();
    lsp_explicit_enabled.disable_built_in_watchtower = Some(false);
    lsp_explicit_enabled.standalone_watchtower_rpc_url = Some("http://127.0.0.1:8227".to_string());
    assert!(validate_watchtower_config(&lsp_explicit_enabled, true).is_ok());

    // Non-LSP with standalone watchtower and disable_built_in_watchtower: true still succeeds.
    assert!(validate_watchtower_config(&lsp_with_disabled_and_standalone, false).is_ok());

    // Non-LSP with neither standalone nor built-in watchtower fails.
    assert!(validate_watchtower_config(&lsp_with_disabled_only, false).is_err());
}

struct RecordingWatchtowerActor;

#[ractor::async_trait]
impl Actor for RecordingWatchtowerActor {
    type Msg = WatchtowerMessage;
    type State = mpsc::UnboundedSender<WatchtowerMessage>;
    type Arguments = mpsc::UnboundedSender<WatchtowerMessage>;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        tx: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(tx)
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        tx: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _ = tx.send(message);
        Ok(())
    }
}

#[tokio::test]
async fn forward_event_to_actor_removes_aborted_funding_channels_and_ignores_expired_offers() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (actor_ref, handle) = Actor::spawn(None, RecordingWatchtowerActor, tx)
        .await
        .expect("spawn recording watchtower actor");

    let aborted_id = Hash256::from([0x11; 32]);
    let abandoned_id = Hash256::from([0x22; 32]);
    let expired_id = Hash256::from([0x33; 32]);
    let sentinel_hash = Hash256::from([0x44; 32]);

    forward_event_to_actor(
        NetworkServiceEvent::ChannelFundingAborted(aborted_id),
        &actor_ref,
    );
    forward_event_to_actor(
        NetworkServiceEvent::ChannelAbandon(abandoned_id),
        &actor_ref,
    );
    forward_event_to_actor(
        NetworkServiceEvent::PendingChannelOfferExpired(expired_id),
        &actor_ref,
    );
    // Sentinel event guarantees the actor processed PendingChannelOfferExpired before we assert.
    forward_event_to_actor(
        NetworkServiceEvent::PreimageRemoved(sentinel_hash),
        &actor_ref,
    );

    assert!(matches!(
        rx.recv().await,
        Some(WatchtowerMessage::RemoveChannel(id)) if id == aborted_id
    ));
    assert!(matches!(
        rx.recv().await,
        Some(WatchtowerMessage::RemoveChannel(id)) if id == abandoned_id
    ));
    assert!(matches!(
        rx.recv().await,
        Some(WatchtowerMessage::RemovePreimage(hash)) if hash == sentinel_hash
    ));

    actor_ref.stop(None);
    handle.await.expect("watchtower actor stopped");
}
