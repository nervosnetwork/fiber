use super::*;

const PAYMENT_HASH: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const ZERO_PREIMAGE: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn lnd_payment(status: lnrpc::payment::PaymentStatus, payment_preimage: &str) -> lnrpc::Payment {
    lnrpc::Payment {
        payment_hash: PAYMENT_HASH.to_string(),
        payment_preimage: payment_preimage.to_string(),
        status: status as i32,
        ..Default::default()
    }
}

#[test]
fn test_lnd_payment_mapper_accepts_successful_zero_preimage() {
    let event = map_lnd_payment_changed_event(lnd_payment(
        lnrpc::payment::PaymentStatus::Succeeded,
        ZERO_PREIMAGE,
    ))
    .expect("payment event should map");

    match event {
        CchTrackingEvent::PaymentChanged {
            payment_preimage,
            status,
            ..
        } => {
            assert_eq!(status, FiberPaymentStatus::Success);
            assert_eq!(
                payment_preimage,
                Some(Hash256::from_str(ZERO_PREIMAGE).expect("zero preimage should parse"))
            );
        }
        CchTrackingEvent::InvoiceChanged { .. } => panic!("expected payment event"),
    }
}

#[test]
fn test_lnd_payment_mapper_keeps_zero_placeholder_empty_before_success() {
    let event = map_lnd_payment_changed_event(lnd_payment(
        lnrpc::payment::PaymentStatus::InFlight,
        ZERO_PREIMAGE,
    ))
    .expect("payment event should map");

    match event {
        CchTrackingEvent::PaymentChanged {
            payment_preimage,
            status,
            ..
        } => {
            assert_eq!(status, FiberPaymentStatus::Inflight);
            assert_eq!(payment_preimage, None);
        }
        CchTrackingEvent::InvoiceChanged { .. } => panic!("expected payment event"),
    }
}

#[test]
fn test_track_payment_request_targets_one_hash_and_streams_inflight_updates() {
    let payment_hash = Hash256::from_str(PAYMENT_HASH).expect("payment hash should parse");
    let request = track_payment_request(payment_hash);

    assert_eq!(request.payment_hash, payment_hash.as_ref());
    assert!(!request.no_inflight_updates);
}

#[tokio::test]
async fn test_payment_tracker_stops_on_current_terminal_state() {
    let tracker = PaymentTracker {
        port: Arc::new(OutputPort::default()),
        payment_hash: Hash256::from_str(PAYMENT_HASH).expect("payment hash should parse"),
        lnd_connection: LndConnectionInfo {
            uri: "https://localhost:10009".parse().unwrap(),
            cert: None,
            macaroon: None,
        },
        token: CancellationToken::new(),
    };

    assert!(tracker
        .on_payment(lnd_payment(
            lnrpc::payment::PaymentStatus::Succeeded,
            ZERO_PREIMAGE,
        ))
        .await
        .expect("successful payment should map"));
    assert!(tracker
        .on_payment(lnd_payment(
            lnrpc::payment::PaymentStatus::Failed,
            ZERO_PREIMAGE,
        ))
        .await
        .expect("failed payment should map"));
    assert!(!tracker
        .on_payment(lnd_payment(
            lnrpc::payment::PaymentStatus::InFlight,
            ZERO_PREIMAGE,
        ))
        .await
        .expect("in-flight payment should map"));
}

impl LndTrackerState {
    pub(crate) async fn new_for_test(args: LndTrackerArgs) -> Self {
        let invoices_client = args
            .lnd_connection
            .create_invoices_client()
            .await
            .expect("create test invoices client");
        Self {
            port: args.port,
            lnd_connection: args.lnd_connection,
            invoices_client,
            token: args.token,
            tracker: args.tracker,
            invoice_queue: VecDeque::new(),
            invoice_trackers: HashMap::new(),
            invoice_reserved_at: HashMap::new(),
            accepted_invoices: HashSet::new(),
            live_invoice_creators: HashSet::new(),
            reconcile_cursor: 0,
            pending_stale_reconcile: None,
            next_invoice_tracker_id: 0,
            restart_stopping_invoices: HashSet::new(),
            subscribe_attempts: Arc::new(Semaphore::new(MAX_CONCURRENT_SUBSCRIBE_ATTEMPTS)),
            payment_queue: VecDeque::new(),
            payment_trackers: HashMap::new(),
            next_payment_tracker_id: 0,
        }
    }

    pub(crate) fn restore_invoice_tracking_for_test(
        &mut self,
        payment_hash: Hash256,
        accepted: bool,
    ) {
        self.restore_invoice_tracking(payment_hash, accepted);
    }

    pub(crate) async fn evict_stale_unpaid_invoice_tracker_with_lookup<F, Fut>(
        &mut self,
        now_secs: u64,
        lookup: F,
    ) -> bool
    where
        F: FnMut(invoicesrpc::LookupInvoiceMsg) -> Fut,
        Fut: std::future::Future<
            Output = std::result::Result<std::result::Result<lnrpc::Invoice, tonic::Status>, ()>,
        >,
    {
        let Some((batch, start)) = self.stale_reconcile_candidates(now_secs) else {
            return false;
        };
        let result = run_stale_reconcile_pass(batch, start, lookup).await;
        self.apply_stale_reconcile_result(result)
    }

    pub(crate) fn apply_stale_reconcile_not_found_for_test(
        &mut self,
        payment_hash: Hash256,
    ) -> bool {
        let reserved_at = self
            .invoice_reserved_at
            .get(&payment_hash)
            .copied()
            .unwrap_or(0);
        self.apply_stale_reconcile_result(StaleReconcilePassResult {
            outcomes: vec![(
                payment_hash,
                reserved_at,
                StaleInvoiceLookupOutcome::NotFound,
            )],
            next_cursor: self.reconcile_cursor,
        })
    }

    pub(crate) fn has_invoice_tracker(&self, payment_hash: &Hash256) -> bool {
        self.invoice_trackers.contains_key(payment_hash)
    }

    pub(crate) fn is_invoice_accepted(&self, payment_hash: &Hash256) -> bool {
        self.accepted_invoices.contains(payment_hash)
    }

    pub(crate) fn backdate_invoice_reservations(&mut self, reserved_at: u64) {
        for ts in self.invoice_reserved_at.values_mut() {
            *ts = reserved_at;
        }
    }

    pub(crate) fn active_invoice_tracker_info(
        &self,
        payment_hash: &Hash256,
    ) -> Option<(u64, CancellationToken)> {
        match self.invoice_trackers.get(payment_hash) {
            Some(InvoiceTrackingState::Active(tracker)) => {
                Some((tracker.tracker_id, tracker.token.clone()))
            }
            _ => None,
        }
    }
}
