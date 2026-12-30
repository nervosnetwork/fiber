use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use crate::cch::trackers::{
    CchTrackingEvent, InvoiceSource, InvoiceTrackingReservationResult, LndConnectionInfo,
    LndTrackerActor, LndTrackerArgs, LndTrackerMessage, LndTrackerState,
    PaymentTrackingReservationResult, MAX_TRACKED_INVOICES, MAX_TRACKED_PAYMENTS,
    STALE_RECONCILE_PASS_BUDGET, UNPAID_TRACKER_RESERVATION_TTL_SECS,
};
use crate::invoice::CkbInvoiceStatus;
use crate::now_timestamp_as_millis_u64;
use fiber_types::Hash256;
use lnd_grpc_tonic_client::{invoicesrpc, lnrpc};
use ractor::{
    concurrency::Duration as RactorDuration, port::OutputPortSubscriberTrait as _, Actor, ActorRef,
    OutputPort,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

// Helper function to create test arguments
fn create_test_args() -> LndTrackerArgs {
    let port = Arc::new(OutputPort::default());
    let tracker = TaskTracker::new();
    let token = CancellationToken::new();
    let lnd_connection = LndConnectionInfo::new(
        // Tracker will keep running because this URI is unreachable
        "https://localhost:10009".parse().unwrap(),
        None,
        None,
    );

    LndTrackerArgs {
        port,
        lnd_connection,
        token,
        tracker,
    }
}

// Helper function to create a test payment hash
fn test_payment_hash(value: u8) -> Hash256 {
    let mut bytes = [0u8; 32];
    bytes[0] = value;
    Hash256::from(bytes)
}

// Helper function to create a test `LndTrackerActor` (without spawning trackers)
async fn create_test_actor() -> (ActorRef<LndTrackerMessage>, tokio::task::JoinHandle<()>) {
    // Use spawn instead of spawn_linked to avoid needing a root actor
    let args = create_test_args();
    let (actor_ref, actor_handle) = Actor::spawn(None, LndTrackerActor, args)
        .await
        .expect("Failed to spawn test actor");

    (actor_ref, actor_handle)
}

async fn reserve_invoice_tracking(
    actor_ref: &ActorRef<LndTrackerMessage>,
    payment_hash: Hash256,
) -> InvoiceTrackingReservationResult {
    ractor::call!(actor_ref, |reply| {
        LndTrackerMessage::ReserveInvoiceTracking(payment_hash, reply)
    })
    .expect("Failed to reserve invoice tracking")
}

async fn reserve_payment_tracking(
    actor_ref: &ActorRef<LndTrackerMessage>,
    payment_hash: Hash256,
) -> PaymentTrackingReservationResult {
    ractor::call!(actor_ref, |reply| {
        LndTrackerMessage::ReservePaymentTracking(payment_hash, reply)
    })
    .expect("Failed to reserve payment tracking")
}

struct TestStateSnapshot {
    invoice_queue_len: usize,
    active_invoice_trackers: usize,
    reserved_invoice_trackers: usize,
    stopping_invoice_trackers: usize,
    tracked_invoices: usize,
    accepted_invoices: usize,
    payment_queue_len: usize,
    active_payment_trackers: usize,
    reserved_payment_trackers: usize,
    tracked_payment_count: usize,
}

async fn get_state(actor_ref: &ActorRef<LndTrackerMessage>) -> TestStateSnapshot {
    let state = actor_ref
        .call(
            LndTrackerMessage::GetState,
            Some(RactorDuration::from_millis(1000)),
        )
        .await
        .expect("Failed to get state")
        .expect("Failed to get state");
    TestStateSnapshot {
        invoice_queue_len: state.invoice_queue_len,
        active_invoice_trackers: state.active_invoice_trackers,
        reserved_invoice_trackers: state.reserved_invoice_trackers,
        stopping_invoice_trackers: state.stopping_invoice_trackers,
        tracked_invoices: state.tracked_invoices,
        accepted_invoices: state.accepted_invoices,
        payment_queue_len: state.payment_queue_len,
        active_payment_trackers: state.active_payment_trackers,
        reserved_payment_trackers: state.reserved_payment_trackers,
        tracked_payment_count: state.tracked_payment_count,
    }
}

#[tokio::test]
async fn test_payment_tracking_reservation_enforces_global_limit() {
    let (actor_ref, _handle) = create_test_actor().await;

    for value in 0..MAX_TRACKED_PAYMENTS {
        assert_eq!(
            reserve_payment_tracking(&actor_ref, test_payment_hash(value as u8)).await,
            PaymentTrackingReservationResult::Reserved
        );
    }
    assert_eq!(
        reserve_payment_tracking(&actor_ref, test_payment_hash(MAX_TRACKED_PAYMENTS as u8)).await,
        PaymentTrackingReservationResult::CapacityExceeded
    );

    let state = get_state(&actor_ref).await;
    assert_eq!(state.reserved_payment_trackers, MAX_TRACKED_PAYMENTS);
    assert_eq!(state.tracked_payment_count, MAX_TRACKED_PAYMENTS);
    assert_eq!(state.active_payment_trackers, 0);
}

#[tokio::test]
async fn test_duplicate_payment_tracking_reservation_is_coalesced() {
    let (actor_ref, _handle) = create_test_actor().await;
    let payment_hash = test_payment_hash(1);

    assert_eq!(
        reserve_payment_tracking(&actor_ref, payment_hash).await,
        PaymentTrackingReservationResult::Reserved
    );
    assert_eq!(
        reserve_payment_tracking(&actor_ref, payment_hash).await,
        PaymentTrackingReservationResult::AlreadyTracked
    );

    let state = get_state(&actor_ref).await;
    assert_eq!(state.reserved_payment_trackers, 1);
    assert_eq!(state.tracked_payment_count, 1);
}

#[tokio::test]
async fn test_stopping_payment_reservation_releases_global_capacity() {
    let (actor_ref, _handle) = create_test_actor().await;

    for value in 0..MAX_TRACKED_PAYMENTS {
        assert_eq!(
            reserve_payment_tracking(&actor_ref, test_payment_hash(value as u8)).await,
            PaymentTrackingReservationResult::Reserved
        );
    }

    actor_ref
        .cast(LndTrackerMessage::StopTrackingPayment(test_payment_hash(0)))
        .expect("Failed to stop payment tracking");
    assert_eq!(
        reserve_payment_tracking(&actor_ref, test_payment_hash(MAX_TRACKED_PAYMENTS as u8)).await,
        PaymentTrackingReservationResult::Reserved
    );

    let state = get_state(&actor_ref).await;
    assert_eq!(state.reserved_payment_trackers, MAX_TRACKED_PAYMENTS);
    assert_eq!(state.tracked_payment_count, MAX_TRACKED_PAYMENTS);
}

#[tokio::test]
async fn test_invoice_tracking_reservation_enforces_global_limit() {
    let (actor_ref, _handle) = create_test_actor().await;

    for value in 0..MAX_TRACKED_INVOICES {
        assert_eq!(
            reserve_invoice_tracking(&actor_ref, test_payment_hash(value as u8)).await,
            InvoiceTrackingReservationResult::Reserved
        );
    }
    assert_eq!(
        reserve_invoice_tracking(&actor_ref, test_payment_hash(MAX_TRACKED_INVOICES as u8)).await,
        InvoiceTrackingReservationResult::CapacityExceeded
    );

    let state = get_state(&actor_ref).await;
    assert_eq!(state.reserved_invoice_trackers, MAX_TRACKED_INVOICES);
    assert_eq!(state.tracked_invoices, MAX_TRACKED_INVOICES);
    assert_eq!(state.invoice_queue_len, 0);
    assert_eq!(state.active_invoice_trackers, 0);
}

#[tokio::test]
async fn test_duplicate_invoice_tracking_reservation_is_coalesced() {
    let (actor_ref, _handle) = create_test_actor().await;
    let payment_hash = test_payment_hash(1);

    assert_eq!(
        reserve_invoice_tracking(&actor_ref, payment_hash).await,
        InvoiceTrackingReservationResult::Reserved
    );
    assert_eq!(
        reserve_invoice_tracking(&actor_ref, payment_hash).await,
        InvoiceTrackingReservationResult::AlreadyTracked
    );

    let state = get_state(&actor_ref).await;
    assert_eq!(state.reserved_invoice_trackers, 1);
    assert_eq!(state.tracked_invoices, 1);
}

#[tokio::test]
async fn test_stopping_reservation_releases_global_capacity() {
    let (actor_ref, _handle) = create_test_actor().await;

    for value in 0..MAX_TRACKED_INVOICES {
        assert_eq!(
            reserve_invoice_tracking(&actor_ref, test_payment_hash(value as u8)).await,
            InvoiceTrackingReservationResult::Reserved
        );
    }

    actor_ref
        .cast(LndTrackerMessage::StopTracking(test_payment_hash(0)))
        .expect("Failed to send StopTracking");
    assert_eq!(
        reserve_invoice_tracking(&actor_ref, test_payment_hash(MAX_TRACKED_INVOICES as u8)).await,
        InvoiceTrackingReservationResult::Reserved
    );

    let state = get_state(&actor_ref).await;
    assert_eq!(state.reserved_invoice_trackers, MAX_TRACKED_INVOICES);
    assert_eq!(state.tracked_invoices, MAX_TRACKED_INVOICES);
}

#[tokio::test]
async fn test_tracking_commits_invoice_tracking_reservation() {
    let (actor_ref, _handle) = create_test_actor().await;
    let payment_hash = test_payment_hash(1);

    assert_eq!(
        reserve_invoice_tracking(&actor_ref, payment_hash).await,
        InvoiceTrackingReservationResult::Reserved
    );
    actor_ref
        .cast(LndTrackerMessage::TrackInvoice(payment_hash))
        .expect("Failed to send TrackInvoice");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state = get_state(&actor_ref).await;
    assert_eq!(state.reserved_invoice_trackers, 0);
    assert_eq!(state.tracked_invoices, 1);
    assert_eq!(state.invoice_queue_len, 0);
    assert_eq!(state.active_invoice_trackers, 1);
}

#[tokio::test]
async fn test_stopping_active_tracker_releases_capacity_after_task_exit() {
    let (actor_ref, _handle) = create_test_actor().await;
    let active_payment_hash = test_payment_hash(0);

    assert_eq!(
        reserve_invoice_tracking(&actor_ref, active_payment_hash).await,
        InvoiceTrackingReservationResult::Reserved
    );
    actor_ref
        .cast(LndTrackerMessage::TrackInvoice(active_payment_hash))
        .expect("Failed to send TrackInvoice");
    for value in 1..MAX_TRACKED_INVOICES {
        assert_eq!(
            reserve_invoice_tracking(&actor_ref, test_payment_hash(value as u8)).await,
            InvoiceTrackingReservationResult::Reserved
        );
    }

    actor_ref
        .cast(LndTrackerMessage::StopTracking(active_payment_hash))
        .expect("Failed to send StopTracking");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state = get_state(&actor_ref).await;
    assert_eq!(state.active_invoice_trackers, 0);
    assert_eq!(state.stopping_invoice_trackers, 0);
    assert_eq!(state.reserved_invoice_trackers, MAX_TRACKED_INVOICES - 1);
    assert_eq!(state.tracked_invoices, MAX_TRACKED_INVOICES - 1);

    assert_eq!(
        reserve_invoice_tracking(&actor_ref, test_payment_hash(MAX_TRACKED_INVOICES as u8)).await,
        InvoiceTrackingReservationResult::Reserved
    );
}

#[tokio::test]
async fn test_retracking_before_stopped_tracker_completes_does_not_duplicate_tracker() {
    let (actor_ref, _handle) = create_test_actor().await;
    let payment_hash = test_payment_hash(1);

    actor_ref
        .cast(LndTrackerMessage::TrackInvoice(payment_hash))
        .expect("Failed to send TrackInvoice");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    actor_ref
        .cast(LndTrackerMessage::StopTracking(payment_hash))
        .expect("Failed to send StopTracking");
    actor_ref
        .cast(LndTrackerMessage::TrackInvoice(payment_hash))
        .expect("Failed to send TrackInvoice");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state = get_state(&actor_ref).await;
    assert_eq!(state.reserved_invoice_trackers, 0);
    assert_eq!(state.tracked_invoices, 1);
    assert_eq!(state.invoice_queue_len, 0);
    assert_eq!(state.active_invoice_trackers, 1);
}

// Test completion decrements active_invoice_trackers counter
#[tokio::test]
async fn test_completion_decrements_counter() {
    let (actor_ref, _handle) = create_test_actor().await;
    let payment_hash = test_payment_hash(1);

    // Add invoice to queue (without processing to avoid LND calls)
    actor_ref
        .cast(LndTrackerMessage::TrackInvoice(payment_hash))
        .expect("Failed to send TrackInvoice");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    // Send completion message (simulating a tracker that finished)
    actor_ref
        .cast(LndTrackerMessage::InvoiceTrackerCompleted {
            payment_hash,
            tracker_id: 0,
            completed_successfully: true,
        })
        .expect("Failed to send completion");

    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    // Verify counter behavior (should handle completion gracefully)
    let final_state = actor_ref
        .call(
            LndTrackerMessage::GetState,
            Some(RactorDuration::from_millis(1000)),
        )
        .await
        .expect("Actor should be responsive after completion");

    assert!(final_state.is_success());
    let final_state = final_state.unwrap();
    assert_eq!(final_state.invoice_queue_len, 0);
    assert_eq!(final_state.active_invoice_trackers, 0);
}

// All globally admitted invoices start immediately instead of waiting behind five long-lived slots.
#[tokio::test]
async fn test_all_admitted_invoices_start_tracking() {
    let (actor_ref, _handle) = create_test_actor().await;

    for i in 0..MAX_TRACKED_INVOICES {
        let payment_hash = test_payment_hash(i as u8);
        actor_ref
            .cast(LndTrackerMessage::TrackInvoice(payment_hash))
            .expect("Failed to send TrackInvoice");
    }

    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state = actor_ref
        .call(
            LndTrackerMessage::GetState,
            Some(RactorDuration::from_millis(1000)),
        )
        .await
        .expect("Failed to get state")
        .expect("Failed to get state");

    assert_eq!(state.invoice_queue_len, 0);
    assert_eq!(state.active_invoice_trackers, MAX_TRACKED_INVOICES);
}

// Persisted orders from before the admission limit may exceed it. Restore them without opening
// more than MAX_TRACKED_INVOICES concurrent subscriptions.
#[tokio::test]
async fn test_restored_invoices_above_global_limit_are_queued() {
    let (actor_ref, _handle) = create_test_actor().await;

    for i in 0..=MAX_TRACKED_INVOICES {
        actor_ref
            .cast(LndTrackerMessage::TrackInvoice(test_payment_hash(i as u8)))
            .expect("Failed to send TrackInvoice");
    }
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state_before = get_state(&actor_ref).await;
    assert_eq!(state_before.invoice_queue_len, 1);
    assert_eq!(state_before.active_invoice_trackers, MAX_TRACKED_INVOICES);

    let completed_hash = test_payment_hash(1);
    actor_ref
        .cast(LndTrackerMessage::InvoiceTrackerCompleted {
            payment_hash: completed_hash,
            tracker_id: 1,
            completed_successfully: true,
        })
        .expect("Failed to send completion");

    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state_after = get_state(&actor_ref).await;
    assert_eq!(state_after.invoice_queue_len, 0);
    assert_eq!(state_after.active_invoice_trackers, MAX_TRACKED_INVOICES);
}

// An unexpected tracker exit restarts without releasing the invoice's admission.
#[tokio::test]
async fn test_failed_tracker_restarts() {
    let (actor_ref, _handle) = create_test_actor().await;
    let payment_hash = test_payment_hash(1);

    // Add invoice to queue (without processing to avoid LND calls)
    actor_ref
        .cast(LndTrackerMessage::TrackInvoice(payment_hash))
        .expect("Failed to send TrackInvoice");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    // Send completion message (simulating a tracker that finished)
    actor_ref
        .cast(LndTrackerMessage::InvoiceTrackerCompleted {
            payment_hash,
            tracker_id: 0,
            completed_successfully: false,
        })
        .expect("Failed to send completion");

    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    // Verify counter behavior (should handle completion gracefully)
    let final_state = actor_ref
        .call(
            LndTrackerMessage::GetState,
            Some(RactorDuration::from_millis(1000)),
        )
        .await
        .expect("Actor should be responsive after completion");

    assert!(final_state.is_success());
    let final_state = final_state.unwrap();
    assert_eq!(final_state.invoice_queue_len, 0);
    assert_eq!(final_state.active_invoice_trackers, 1);
}

#[tokio::test]
async fn test_duplicate_tracking_requests_are_coalesced() {
    let (actor_ref, _handle) = create_test_actor().await;
    let payment_hash = test_payment_hash(2);

    for _ in 0..6 {
        actor_ref
            .cast(LndTrackerMessage::TrackInvoice(payment_hash))
            .expect("Failed to send TrackInvoice");
    }
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state = actor_ref
        .call(
            LndTrackerMessage::GetState,
            Some(RactorDuration::from_millis(1000)),
        )
        .await
        .expect("Failed to get state")
        .expect("Failed to get state");

    assert_eq!(state.invoice_queue_len, 0);
    assert_eq!(state.active_invoice_trackers, 1);
}

#[tokio::test]
async fn test_stopped_tracker_is_not_requeued_after_failure() {
    let (actor_ref, _handle) = create_test_actor().await;
    let payment_hash = test_payment_hash(3);

    actor_ref
        .cast(LndTrackerMessage::TrackInvoice(payment_hash))
        .expect("Failed to send TrackInvoice");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    actor_ref
        .cast(LndTrackerMessage::StopTracking(payment_hash))
        .expect("Failed to send StopTracking");
    actor_ref
        .cast(LndTrackerMessage::InvoiceTrackerCompleted {
            payment_hash,
            tracker_id: 0,
            completed_successfully: false,
        })
        .expect("Failed to send completion");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state = actor_ref
        .call(
            LndTrackerMessage::GetState,
            Some(RactorDuration::from_millis(1000)),
        )
        .await
        .expect("Failed to get state")
        .expect("Failed to get state");

    assert_eq!(state.invoice_queue_len, 0);
    assert_eq!(state.active_invoice_trackers, 0);
}

#[tokio::test]
async fn test_duplicate_payment_tracking_is_idempotent() {
    let (actor_ref, _handle) = create_test_actor().await;
    let payment_hash = test_payment_hash(7);

    assert_eq!(
        reserve_payment_tracking(&actor_ref, payment_hash).await,
        PaymentTrackingReservationResult::Reserved
    );
    actor_ref
        .cast(LndTrackerMessage::TrackPayment(payment_hash))
        .expect("Failed to send first TrackPayment");
    actor_ref
        .cast(LndTrackerMessage::TrackPayment(payment_hash))
        .expect("Failed to send duplicate TrackPayment");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state = get_state(&actor_ref).await;
    assert_eq!(state.active_payment_trackers, 1);
    assert_eq!(state.reserved_payment_trackers, 0);
    assert_eq!(state.tracked_payment_count, 1);
}

#[tokio::test]
async fn test_restored_payments_above_global_limit_are_queued() {
    let (actor_ref, _handle) = create_test_actor().await;

    for value in 0..=MAX_TRACKED_PAYMENTS {
        let payment_hash = test_payment_hash(value as u8);
        actor_ref
            .cast(LndTrackerMessage::RestorePaymentTracking(payment_hash))
            .expect("Failed to restore payment tracking");
        actor_ref
            .cast(LndTrackerMessage::TrackPayment(payment_hash))
            .expect("Failed to track restored payment");
    }
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state_before = get_state(&actor_ref).await;
    assert_eq!(state_before.active_payment_trackers, MAX_TRACKED_PAYMENTS);
    assert_eq!(state_before.payment_queue_len, 1);
    assert_eq!(state_before.tracked_payment_count, MAX_TRACKED_PAYMENTS + 1);

    actor_ref
        .cast(LndTrackerMessage::PaymentTrackerCompleted {
            payment_hash: test_payment_hash(0),
            tracker_id: 0,
        })
        .expect("Failed to complete payment tracker");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state_after = get_state(&actor_ref).await;
    assert_eq!(state_after.active_payment_trackers, MAX_TRACKED_PAYMENTS);
    assert_eq!(state_after.payment_queue_len, 0);
    assert_eq!(state_after.tracked_payment_count, MAX_TRACKED_PAYMENTS);
}

#[tokio::test]
async fn test_payment_tracker_completion_and_cancellation_cleanup_state() {
    let (actor_ref, _handle) = create_test_actor().await;
    let completed_hash = test_payment_hash(8);
    let cancelled_hash = test_payment_hash(9);

    actor_ref
        .cast(LndTrackerMessage::TrackPayment(completed_hash))
        .expect("Failed to track completed payment");
    actor_ref
        .cast(LndTrackerMessage::TrackPayment(cancelled_hash))
        .expect("Failed to track cancelled payment");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    actor_ref
        .cast(LndTrackerMessage::PaymentTrackerCompleted {
            payment_hash: completed_hash,
            tracker_id: 0,
        })
        .expect("Failed to complete payment tracker");
    actor_ref
        .cast(LndTrackerMessage::StopTrackingPayment(cancelled_hash))
        .expect("Failed to cancel payment tracker");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let state = get_state(&actor_ref).await;
    assert_eq!(state.active_payment_trackers, 0);
}

#[tokio::test]
async fn test_restore_invoice_tracking_preserves_accepted_through_track_invoice() {
    let (actor_ref, _handle) = create_test_actor().await;
    let accepted_hash = test_payment_hash(20);
    let pending_hash = test_payment_hash(21);

    actor_ref
        .cast(LndTrackerMessage::RestoreInvoiceTracking {
            payment_hash: accepted_hash,
            accepted: true,
        })
        .expect("Failed to restore accepted invoice tracking");
    actor_ref
        .cast(LndTrackerMessage::RestoreInvoiceTracking {
            payment_hash: pending_hash,
            accepted: false,
        })
        .expect("Failed to restore pending invoice tracking");

    let reserved_state = get_state(&actor_ref).await;
    assert_eq!(reserved_state.reserved_invoice_trackers, 2);
    assert_eq!(reserved_state.tracked_invoices, 2);
    assert_eq!(reserved_state.accepted_invoices, 1);

    actor_ref
        .cast(LndTrackerMessage::TrackInvoice(accepted_hash))
        .expect("Failed to track restored accepted invoice");
    actor_ref
        .cast(LndTrackerMessage::TrackInvoice(pending_hash))
        .expect("Failed to track restored pending invoice");
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    let active_state = get_state(&actor_ref).await;
    assert_eq!(active_state.reserved_invoice_trackers, 0);
    assert_eq!(active_state.active_invoice_trackers, 2);
    assert_eq!(active_state.tracked_invoices, 2);
    assert_eq!(active_state.accepted_invoices, 1);
}

#[derive(Default)]
struct MockLndInvoicesClient {
    lookup_responses: Mutex<HashMap<Hash256, std::result::Result<lnrpc::Invoice, tonic::Status>>>,
    lookup_calls: std::sync::atomic::AtomicUsize,
}

impl MockLndInvoicesClient {
    fn lookup_calls(&self) -> usize {
        self.lookup_calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn set_invoice_state(&self, payment_hash: Hash256, state: lnrpc::invoice::InvoiceState) {
        self.lookup_responses.lock().unwrap().insert(
            payment_hash,
            Ok(lnrpc::Invoice {
                r_hash: payment_hash.as_ref().to_vec(),
                state: state as i32,
                ..Default::default()
            }),
        );
    }

    fn set_lookup_error(&self, payment_hash: Hash256, status: tonic::Status) {
        self.lookup_responses
            .lock()
            .unwrap()
            .insert(payment_hash, Err(status));
    }
    fn lookup(
        &self,
        request: invoicesrpc::LookupInvoiceMsg,
    ) -> std::result::Result<lnrpc::Invoice, tonic::Status> {
        self.lookup_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let Some(invoicesrpc::lookup_invoice_msg::InvoiceRef::PaymentHash(hash_bytes)) =
            request.invoice_ref
        else {
            return Err(tonic::Status::invalid_argument("expected payment hash"));
        };
        let hash = Hash256::try_from(hash_bytes.as_slice())
            .map_err(|_| tonic::Status::invalid_argument("invalid payment hash"))?;
        self.lookup_responses
            .lock()
            .unwrap()
            .get(&hash)
            .cloned()
            .unwrap_or_else(|| Err(tonic::Status::not_found("unable to locate invoice")))
    }
}

async fn evict_with_mock(
    state: &mut LndTrackerState,
    now_secs: u64,
    client: &MockLndInvoicesClient,
) -> bool {
    state
        .evict_stale_unpaid_invoice_tracker_with_lookup(now_secs, |req| {
            let res = client.lookup(req);
            async move { Ok(res) }
        })
        .await
}

fn create_test_args_with_port() -> (LndTrackerArgs, Arc<OutputPort<CchTrackingEvent>>) {
    let args = create_test_args();
    let port = args.port.clone();
    (args, port)
}

struct EventCollector;

#[async_trait::async_trait]
impl Actor for EventCollector {
    type Msg = CchTrackingEvent;
    type State = Arc<Mutex<Vec<CchTrackingEvent>>>;
    type Arguments = Arc<Mutex<Vec<CchTrackingEvent>>>;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ractor::ActorProcessingErr> {
        Ok(args)
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ractor::ActorProcessingErr> {
        state.lock().unwrap().push(message);
        Ok(())
    }
}

#[tokio::test]
async fn test_restored_accepted_invoice_is_protected_from_stale_unpaid_eviction() {
    let client = MockLndInvoicesClient::default();
    let (args, _port) = create_test_args_with_port();
    let mut state = LndTrackerState::new_for_test(args).await;

    // Fill capacity with MAX_TRACKED_INVOICES restored accepted invoices.
    for value in 0..MAX_TRACKED_INVOICES {
        let hash = test_payment_hash(value as u8);
        client.set_invoice_state(hash, lnrpc::invoice::InvoiceState::Canceled);
        state.restore_invoice_tracking_for_test(hash, true);
    }

    let now_secs = now_timestamp_as_millis_u64() / 1000;
    let after_ttl = now_secs + UNPAID_TRACKER_RESERVATION_TTL_SECS + 1;

    // Even after the unpaid reservation TTL elapses under full capacity,
    // none of the restored accepted invoices may be evicted.
    assert!(!evict_with_mock(&mut state, after_ttl, &client).await);
    for value in 0..MAX_TRACKED_INVOICES {
        let hash = test_payment_hash(value as u8);
        assert!(state.has_invoice_tracker(&hash));
        assert!(state.is_invoice_accepted(&hash));
    }

    // Now test a table with (MAX_TRACKED_INVOICES - 1) accepted + 1 unpaid restored invoice
    // that LND confirms is canceled: only the canceled unpaid invoice is evicted once TTL elapses.
    let mixed_client = MockLndInvoicesClient::default();
    let (mixed_args, _mixed_port) = create_test_args_with_port();
    let mut mixed_state = LndTrackerState::new_for_test(mixed_args).await;
    let unpaid_hash = test_payment_hash(0);
    mixed_client.set_invoice_state(unpaid_hash, lnrpc::invoice::InvoiceState::Canceled);
    mixed_state.restore_invoice_tracking_for_test(unpaid_hash, false);
    for value in 1..MAX_TRACKED_INVOICES {
        mixed_state.restore_invoice_tracking_for_test(test_payment_hash(value as u8), true);
    }

    let before_ttl = now_secs + UNPAID_TRACKER_RESERVATION_TTL_SECS - 1;
    assert!(!evict_with_mock(&mut mixed_state, before_ttl, &mixed_client).await);
    assert!(mixed_state.has_invoice_tracker(&unpaid_hash));

    assert!(evict_with_mock(&mut mixed_state, after_ttl, &mixed_client).await);
    assert!(!mixed_state.has_invoice_tracker(&unpaid_hash));
    for value in 1..MAX_TRACKED_INVOICES {
        let hash = test_payment_hash(value as u8);
        assert!(mixed_state.has_invoice_tracker(&hash));
        assert!(mixed_state.is_invoice_accepted(&hash));
    }
    // No further eviction is possible once only accepted invoices remain.
    assert!(!evict_with_mock(&mut mixed_state, after_ttl + 60, &mixed_client).await);
}

#[tokio::test]
async fn test_evict_stale_unpaid_invoice_reconciles_with_lnd_before_eviction() {
    let client = MockLndInvoicesClient::default();
    let (args, port) = create_test_args_with_port();
    let events = Arc::new(Mutex::new(Vec::new()));
    let (collector, _collector_handle) = Actor::spawn(None, EventCollector, events.clone())
        .await
        .expect("spawn event collector");
    collector.subscribe_to_port(&port);

    let mut state = LndTrackerState::new_for_test(args).await;
    let open_hash = test_payment_hash(1);
    let accepted_hash = test_payment_hash(2);
    let settled_hash = test_payment_hash(3);
    let rpc_err_hash = test_payment_hash(4);
    let canceled_hash = test_payment_hash(5);
    let unissued_hash = test_payment_hash(6);

    client.set_invoice_state(open_hash, lnrpc::invoice::InvoiceState::Open);
    client.set_invoice_state(accepted_hash, lnrpc::invoice::InvoiceState::Accepted);
    client.set_invoice_state(settled_hash, lnrpc::invoice::InvoiceState::Settled);
    client.set_lookup_error(rpc_err_hash, tonic::Status::unavailable("lnd down"));
    client.set_invoice_state(canceled_hash, lnrpc::invoice::InvoiceState::Canceled);
    // unissued_hash is absent from MockLndInvoicesClient -> returns NotFound.

    let now_secs = now_timestamp_as_millis_u64() / 1000;
    let after_ttl = now_secs + UNPAID_TRACKER_RESERVATION_TTL_SECS + 1;

    // 1. Open, Accepted, and Settled invoices must NOT be evicted.
    //    Accepted and Settled must be marked accepted.
    state.restore_invoice_tracking_for_test(open_hash, false);
    state.restore_invoice_tracking_for_test(accepted_hash, false);
    state.restore_invoice_tracking_for_test(settled_hash, false);
    assert!(!evict_with_mock(&mut state, after_ttl, &client).await);
    assert!(state.has_invoice_tracker(&open_hash));
    assert!(!state.is_invoice_accepted(&open_hash));
    assert!(state.has_invoice_tracker(&accepted_hash));
    assert!(state.is_invoice_accepted(&accepted_hash));
    assert!(state.has_invoice_tracker(&settled_hash));
    assert!(state.is_invoice_accepted(&settled_hash));

    // 2. Transient LND RPC error must fail closed (do NOT evict).
    state.restore_invoice_tracking_for_test(rpc_err_hash, false);
    assert!(!evict_with_mock(&mut state, after_ttl, &client).await);
    assert!(state.has_invoice_tracker(&rpc_err_hash));

    // 3. LND-confirmed Canceled invoice IS evicted and emits Cancelled (not synthetic Expired).
    let (canceled_args, canceled_port) = create_test_args_with_port();
    let canceled_events = Arc::new(Mutex::new(Vec::new()));
    let (canceled_collector, _handle2) =
        Actor::spawn(None, EventCollector, canceled_events.clone())
            .await
            .expect("spawn canceled collector");
    canceled_collector.subscribe_to_port(&canceled_port);
    let mut canceled_state = LndTrackerState::new_for_test(canceled_args).await;
    canceled_state.restore_invoice_tracking_for_test(canceled_hash, false);
    assert!(evict_with_mock(&mut canceled_state, after_ttl, &client).await);
    assert!(!canceled_state.has_invoice_tracker(&canceled_hash));
    tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    {
        let recorded = canceled_events.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(matches!(
            recorded[0],
            CchTrackingEvent::InvoiceChanged {
                payment_hash,
                source: InvoiceSource::Lightning,
                status: CkbInvoiceStatus::Cancelled,
                ..
            } if payment_hash == canceled_hash
        ));
    }

    // 4. Unissued reservation (LND NotFound) IS reclaimed without emitting synthetic Expired.
    let (unissued_args, unissued_port) = create_test_args_with_port();
    let unissued_events = Arc::new(Mutex::new(Vec::new()));
    let (unissued_collector, _handle3) =
        Actor::spawn(None, EventCollector, unissued_events.clone())
            .await
            .expect("spawn unissued collector");
    unissued_collector.subscribe_to_port(&unissued_port);
    let mut unissued_state = LndTrackerState::new_for_test(unissued_args).await;
    unissued_state.restore_invoice_tracking_for_test(unissued_hash, false);
    assert!(evict_with_mock(&mut unissued_state, after_ttl, &client).await);
    assert!(!unissued_state.has_invoice_tracker(&unissued_hash));
    tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    assert!(
        unissued_events.lock().unwrap().is_empty(),
        "reclaiming an unissued reservation must not emit synthetic Expired"
    );
    assert!(
        events.lock().unwrap().is_empty(),
        "non-evicted invoices must not emit synthetic events"
    );
}

#[tokio::test]
async fn test_payment_tracking_reservation_is_coupled_to_stop_not_ttl() {
    let (actor_ref, _handle) = create_test_actor().await;

    for value in 0..MAX_TRACKED_PAYMENTS {
        assert_eq!(
            reserve_payment_tracking(&actor_ref, test_payment_hash(value as u8)).await,
            PaymentTrackingReservationResult::Reserved
        );
    }

    // Reservations remain held until explicitly released via StopTrackingPayment.
    assert_eq!(
        reserve_payment_tracking(&actor_ref, test_payment_hash(MAX_TRACKED_PAYMENTS as u8)).await,
        PaymentTrackingReservationResult::CapacityExceeded
    );

    // Explicit lifecycle release frees the slot immediately.
    actor_ref
        .cast(LndTrackerMessage::StopTrackingPayment(test_payment_hash(0)))
        .expect("Failed to stop payment tracking");
    assert_eq!(
        reserve_payment_tracking(&actor_ref, test_payment_hash(MAX_TRACKED_PAYMENTS as u8)).await,
        PaymentTrackingReservationResult::Reserved
    );
}

struct PreloadedLndTrackerActor;

#[async_trait::async_trait]
impl Actor for PreloadedLndTrackerActor {
    type Msg = LndTrackerMessage;
    type State = LndTrackerState;
    type Arguments = LndTrackerState;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ractor::ActorProcessingErr> {
        Ok(args)
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ractor::ActorProcessingErr> {
        LndTrackerActor.handle(myself, message, state).await
    }
}

#[tokio::test(start_paused = true)]
async fn test_stale_reconcile_pass_clamps_lookup_timeout_to_remaining_budget() {
    let (args, _port) = create_test_args_with_port();
    let mut state = LndTrackerState::new_for_test(args).await;

    for value in 0..3u8 {
        state.restore_invoice_tracking_for_test(test_payment_hash(value), false);
    }

    let now_secs = now_timestamp_as_millis_u64() / 1000;
    let after_ttl = now_secs + UNPAID_TRACKER_RESERVATION_TTL_SECS + 1;

    let started = tokio::time::Instant::now();
    let evicted = state
        .evict_stale_unpaid_invoice_tracker_with_lookup(after_ttl, |req| async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(190)).await;
            let r_hash = match req.invoice_ref {
                Some(invoicesrpc::lookup_invoice_msg::InvoiceRef::PaymentHash(bytes)) => bytes,
                _ => Vec::new(),
            };
            Ok(Ok(lnrpc::Invoice {
                r_hash,
                state: lnrpc::invoice::InvoiceState::Open as i32,
                ..Default::default()
            }))
        })
        .await;
    let elapsed = started.elapsed();

    assert!(!evicted);
    assert!(
        elapsed <= STALE_RECONCILE_PASS_BUDGET,
        "reconcile pass overran budget: elapsed={elapsed:?}, budget={STALE_RECONCILE_PASS_BUDGET:?}"
    );
}

#[tokio::test]
async fn test_stale_reconcile_does_not_block_other_actor_messages() {
    // Bind a TCP listener that accepts connections and never sends any HTTP/2 bytes,
    // causing LND lookup_invoice_v2 RPCs to hang until their timeout expires.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind hanging tcp listener");
    let addr = listener.local_addr().expect("listener local addr");
    let listener_token = CancellationToken::new();
    let listener_token_clone = listener_token.clone();
    let _listener_task = tokio::spawn(async move {
        let mut sockets = Vec::new();
        loop {
            tokio::select! {
                _ = listener_token_clone.cancelled() => break,
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        sockets.push(stream);
                    } else {
                        break;
                    }
                }
            }
        }
    });

    let port = Arc::new(OutputPort::default());
    let tracker = TaskTracker::new();
    let token = CancellationToken::new();
    let args = LndTrackerArgs {
        port,
        lnd_connection: LndConnectionInfo::new(
            format!("http://{addr}").parse().unwrap(),
            None,
            None,
        ),
        token: token.clone(),
        tracker,
    };

    let mut state = LndTrackerState::new_for_test(args).await;
    for value in 0..MAX_TRACKED_INVOICES {
        state.restore_invoice_tracking_for_test(test_payment_hash(value as u8), false);
    }
    state.backdate_invoice_reservations(0);

    let (actor_ref, _actor_handle) = Actor::spawn(None, PreloadedLndTrackerActor, state)
        .await
        .expect("spawn preloaded tracker actor");

    // Trigger background stale reconciliation at full capacity against the hanging TCP listener.
    let first_actor = actor_ref.clone();
    let first_hash = test_payment_hash(MAX_TRACKED_INVOICES as u8);
    let first_reserve_task =
        tokio::spawn(async move { reserve_invoice_tracking(&first_actor, first_hash).await });

    // Allow the actor to receive ReserveInvoiceTracking and spawn the background pass.
    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

    // A concurrent 2nd ReserveInvoiceTracking during the pass immediately gets CapacityExceeded
    // without waiting, and unrelated actor messages are handled without head-of-line blocking.
    let started = tokio::time::Instant::now();
    assert_eq!(
        reserve_invoice_tracking(
            &actor_ref,
            test_payment_hash((MAX_TRACKED_INVOICES + 1) as u8)
        )
        .await,
        InvoiceTrackingReservationResult::CapacityExceeded
    );
    assert_eq!(
        reserve_payment_tracking(&actor_ref, test_payment_hash(200)).await,
        PaymentTrackingReservationResult::Reserved
    );
    actor_ref
        .cast(LndTrackerMessage::MarkInvoiceAccepted(test_payment_hash(0)))
        .expect("cast MarkInvoiceAccepted");
    actor_ref
        .cast(LndTrackerMessage::StopTracking(test_payment_hash(1)))
        .expect("cast StopTracking");
    let snapshot = get_state(&actor_ref).await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < tokio::time::Duration::from_millis(250),
        "actor mailbox was blocked by stale reconciliation: elapsed={elapsed:?}"
    );
    assert_eq!(snapshot.accepted_invoices, 1);
    assert_eq!(snapshot.tracked_invoices, MAX_TRACKED_INVOICES - 1);
    assert_eq!(snapshot.reserved_payment_trackers, 1);

    // The 1st ReserveInvoiceTracking waiter resolves promptly once the background pass finishes.
    let first_result =
        tokio::time::timeout(tokio::time::Duration::from_secs(2), first_reserve_task)
            .await
            .expect("first ReserveInvoiceTracking call timed out")
            .expect("first reserve task join");
    assert_eq!(first_result, InvoiceTrackingReservationResult::Reserved);

    token.cancel();
    listener_token.cancel();
}

#[tokio::test]
async fn test_evicted_then_reentered_active_invoice_ignores_stale_completion() {
    let client = MockLndInvoicesClient::default();
    let (args, _port) = create_test_args_with_port();
    let token = args.token.clone();
    let mut state = LndTrackerState::new_for_test(args).await;
    let (dummy_actor, _dummy_handle) = create_test_actor().await;

    let payment_hash = test_payment_hash(42);
    client.set_invoice_state(payment_hash, lnrpc::invoice::InvoiceState::Canceled);

    // 1. Reserve and activate the invoice tracker -> obtains old_tracker_id & old_token.
    state.restore_invoice_tracking_for_test(payment_hash, false);
    LndTrackerActor
        .handle(
            dummy_actor.clone(),
            LndTrackerMessage::TrackInvoice(payment_hash),
            &mut state,
        )
        .await
        .expect("activate first invoice tracker");
    let (old_tracker_id, old_token) = state
        .active_invoice_tracker_info(&payment_hash)
        .expect("first tracker should be active");
    assert!(!old_token.is_cancelled());

    // 2. Evict the active tracker as stale + LND-confirmed Canceled.
    let now_secs = now_timestamp_as_millis_u64() / 1000;
    let after_ttl = now_secs + UNPAID_TRACKER_RESERVATION_TTL_SECS + 1;
    assert!(evict_with_mock(&mut state, after_ttl, &client).await);
    assert!(old_token.is_cancelled());
    assert!(!state.has_invoice_tracker(&payment_hash));

    // 3. Re-reserve and re-activate the same payment_hash with a new tracker_id.
    state.restore_invoice_tracking_for_test(payment_hash, false);
    LndTrackerActor
        .handle(
            dummy_actor.clone(),
            LndTrackerMessage::TrackInvoice(payment_hash),
            &mut state,
        )
        .await
        .expect("activate second invoice tracker");
    let (new_tracker_id, new_token) = state
        .active_invoice_tracker_info(&payment_hash)
        .expect("second tracker should be active");
    assert_ne!(new_tracker_id, old_tracker_id);
    assert!(!new_token.is_cancelled());

    // 4. Deliver stale InvoiceTrackerCompleted messages for old_tracker_id (both success & failure).
    for completed_successfully in [true, false] {
        LndTrackerActor
            .handle(
                dummy_actor.clone(),
                LndTrackerMessage::InvoiceTrackerCompleted {
                    payment_hash,
                    tracker_id: old_tracker_id,
                    completed_successfully,
                },
                &mut state,
            )
            .await
            .expect("handle stale completion");
        let (current_id, current_token) = state
            .active_invoice_tracker_info(&payment_hash)
            .expect("new active tracker must remain intact after stale completion");
        assert_eq!(current_id, new_tracker_id);
        assert!(!current_token.is_cancelled());
        assert!(!new_token.is_cancelled());
    }

    // 5. Delivering the current tracker_id completion cleans up the tracker normally.
    LndTrackerActor
        .handle(
            dummy_actor,
            LndTrackerMessage::InvoiceTrackerCompleted {
                payment_hash,
                tracker_id: new_tracker_id,
                completed_successfully: true,
            },
            &mut state,
        )
        .await
        .expect("handle current completion");
    assert!(!state.has_invoice_tracker(&payment_hash));

    token.cancel();
}

#[tokio::test]
async fn test_live_invoice_creator_reservation_protected_until_track_invoice() {
    let client = MockLndInvoicesClient::default();
    let (args, _port) = create_test_args_with_port();
    let token = args.token.clone();
    let mut state = LndTrackerState::new_for_test(args).await;
    let (dummy_actor, _dummy_handle) = create_test_actor().await;

    let payment_hash = test_payment_hash(77);
    client.set_lookup_error(
        payment_hash,
        tonic::Status::not_found("unable to locate invoice"),
    );

    // 1. Reserve via ReserveInvoiceTracking (adds payment_hash to live_invoice_creators).
    let (tx, rx) = ractor::concurrency::oneshot();
    let reply_port = ractor::RpcReplyPort::from(tx);
    LndTrackerActor
        .handle(
            dummy_actor.clone(),
            LndTrackerMessage::ReserveInvoiceTracking(payment_hash, reply_port),
            &mut state,
        )
        .await
        .expect("reserve invoice tracking");
    assert_eq!(
        rx.await.expect("receive reservation result"),
        InvoiceTrackingReservationResult::Reserved
    );
    assert!(state.has_invoice_tracker(&payment_hash));

    // 2. Even after UNPAID_TRACKER_RESERVATION_TTL_SECS and LND reporting NotFound,
    // stale candidate selection must skip live_invoice_creators without issuing an LND lookup.
    let now_secs = now_timestamp_as_millis_u64() / 1000;
    let after_ttl = now_secs + UNPAID_TRACKER_RESERVATION_TTL_SECS + 1;
    assert!(
        !evict_with_mock(&mut state, after_ttl, &client).await,
        "live invoice creator reservation must not be evicted before TrackInvoice"
    );
    assert_eq!(client.lookup_calls(), 0);
    assert!(state.has_invoice_tracker(&payment_hash));

    // 3. Even if a stale reconciliation result arrives carrying NotFound while the creator is
    // still live, apply_stale_reconcile_result must skip eviction.
    assert!(
        !state.apply_stale_reconcile_not_found_for_test(payment_hash),
        "apply_stale_reconcile_result must not evict an entry in live_invoice_creators"
    );
    assert!(state.has_invoice_tracker(&payment_hash));

    // 4. Once TrackInvoice runs (clearing live_invoice_creators), the reservation becomes
    // eligible for stale reconciliation and is reclaimed when LND confirms NotFound.
    LndTrackerActor
        .handle(
            dummy_actor,
            LndTrackerMessage::TrackInvoice(payment_hash),
            &mut state,
        )
        .await
        .expect("track invoice");
    assert!(
        evict_with_mock(&mut state, after_ttl, &client).await,
        "reservation must become reclaimable after TrackInvoice clears live_invoice_creators"
    );
    assert_eq!(client.lookup_calls(), 1);
    assert!(!state.has_invoice_tracker(&payment_hash));

    token.cancel();
}

#[tokio::test]
async fn test_reserve_invoice_tracking_closed_reply_port_does_not_leak_slot() {
    let (args, _port) = create_test_args_with_port();
    let token = args.token.clone();
    let mut state = LndTrackerState::new_for_test(args).await;
    let (dummy_actor, _dummy_handle) = create_test_actor().await;

    let payment_hash = test_payment_hash(88);
    let (tx, rx) = ractor::concurrency::oneshot();
    drop(rx);
    let reply_port = ractor::RpcReplyPort::from(tx);

    LndTrackerActor
        .handle(
            dummy_actor,
            LndTrackerMessage::ReserveInvoiceTracking(payment_hash, reply_port),
            &mut state,
        )
        .await
        .expect("handle closed reply port");
    assert!(
        !state.has_invoice_tracker(&payment_hash),
        "closed ReserveInvoiceTracking caller must not leak an invoice tracker slot"
    );

    token.cancel();
}
