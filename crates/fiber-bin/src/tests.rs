use super::{forward_event_to_actor, validate_watchtower_config};
use fnn::fiber_types::Hash256;
use fnn::watchtower::WatchtowerMessage;
use fnn::{FiberConfig, NetworkServiceEvent};
use ractor::{Actor, ActorProcessingErr, ActorRef};
use tokio::sync::mpsc;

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
