use super::*;
use crate::tests::TestMessage;

use super::{is_lnd_invoice_not_found, DeferredInvoiceStatus, LND_NO_INVOICES_CREATED_ERROR};
use crate::invoice::CkbInvoiceStatus;

struct TestSubscriptionSink;

#[async_trait::async_trait]
impl Actor for TestSubscriptionSink {
    type Msg = CchMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        (): Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        _message: Self::Msg,
        _state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        Ok(())
    }
}

#[tokio::test]
async fn cancelled_subscription_exits_during_websocket_handshake() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stalled WebSocket server");
    let (actor, _handle) = Actor::spawn(None, TestSubscriptionSink, ())
        .await
        .expect("spawn subscription sink");
    let token = CancellationToken::new();
    let worker = tokio::spawn(subscribe_store_changes_ws(
        format!("ws://{}", listener.local_addr().expect("listener address")),
        actor.clone(),
        token.clone(),
    ));
    let (_connection, _) =
        tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept())
            .await
            .expect("WebSocket connection started")
            .expect("accept WebSocket connection");
    token.cancel();
    tokio::time::timeout(std::time::Duration::from_millis(500), worker)
        .await
        .expect("subscription stops when cancelled")
        .expect("subscription task completed");
    actor.stop(None);
}

#[test]
fn test_deferred_invoice_status_merge_does_not_regress() {
    let mut deferred = DeferredInvoiceStatus {
        status: CkbInvoiceStatus::Received,
        failure_reason: None,
    };

    deferred.merge(DeferredInvoiceStatus {
        status: CkbInvoiceStatus::Open,
        failure_reason: None,
    });

    assert_eq!(deferred.status, CkbInvoiceStatus::Received);
}

#[test]
fn test_lnd_invoice_not_found_status_classification() {
    assert!(is_lnd_invoice_not_found(&tonic::Status::not_found(
        "unable to locate invoice",
    )));
    assert!(is_lnd_invoice_not_found(&tonic::Status::unknown(
        LND_NO_INVOICES_CREATED_ERROR,
    )));
    assert!(!is_lnd_invoice_not_found(&tonic::Status::unknown(
        "database unavailable",
    )));
}

pub(crate) fn handle_test_message<S: CchOrderStore>(state: &mut CchState<S>, message: TestMessage) {
    match message {
        TestMessage::InsertOrder(order, port) => {
            let result = state.store.insert_cch_order(order).map_err(Into::into);
            if !port.is_closed() {
                let _ = port.send(result);
            }
        }
        TestMessage::GetStartupRecoveryStatus(port) => {
            let _ = port.send(state.startup_recovery_in_progress);
        }
    }
}
