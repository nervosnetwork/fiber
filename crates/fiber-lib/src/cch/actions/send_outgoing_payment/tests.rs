use super::*;

#[test]
fn test_lnd_permanent_payment_error_returns_failed_event() {
    let payment_hash = Hash256::from([42; 32]);
    let error = tonic::Status::unknown("self-payments not allowed");

    let event = SendLightningOutgoingPaymentExecutor::event_for_payment_error(payment_hash, &error)
        .expect("permanent errors should be converted into tracking events");

    match event {
        CchTrackingEvent::PaymentChanged {
            payment_hash: event_payment_hash,
            source,
            payment_preimage,
            status,
            failure_reason,
        } => {
            assert_eq!(event_payment_hash, payment_hash);
            assert_eq!(source, PaymentSource::Lightning);
            assert_eq!(payment_preimage, None);
            assert_eq!(status, PaymentStatus::Failed);
            assert!(failure_reason
                .expect("failed payment should include a reason")
                .contains("self-payments not allowed"));
        }
        CchTrackingEvent::InvoiceChanged { .. } => {
            panic!("payment errors should not produce invoice events")
        }
    }
}

#[test]
fn test_lnd_already_exists_payment_error_returns_inflight_event() {
    let payment_hash = Hash256::from([43; 32]);
    let error = tonic::Status::already_exists("payment is in flight");

    let event = SendLightningOutgoingPaymentExecutor::event_for_payment_error(payment_hash, &error)
        .expect("already-existing payments should be tracked rather than retried");

    match event {
        CchTrackingEvent::PaymentChanged {
            payment_hash: event_payment_hash,
            source,
            payment_preimage,
            status,
            failure_reason,
        } => {
            assert_eq!(event_payment_hash, payment_hash);
            assert_eq!(source, PaymentSource::Lightning);
            assert_eq!(payment_preimage, None);
            assert_eq!(status, PaymentStatus::Inflight);
            assert_eq!(failure_reason, None);
        }
        CchTrackingEvent::InvoiceChanged { .. } => {
            panic!("payment errors should not produce invoice events")
        }
    }
}

#[test]
fn test_lnd_transient_payment_error_remains_retryable() {
    let payment_hash = Hash256::from([44; 32]);
    let error = tonic::Status::unavailable("lnd is unavailable");

    let result =
        SendLightningOutgoingPaymentExecutor::event_for_payment_error(payment_hash, &error);

    let error = result.expect_err("transient errors should be returned for actor retry");
    assert!(error.to_string().contains("lnd is unavailable"));
}

#[test]
fn test_cch01_lightning_cltv_limit_rejects_sub_block_expiry() {
    assert_eq!(
        SendOutgoingPaymentDispatcher::lightning_cltv_limit_blocks(0),
        None
    );
    assert_eq!(
        SendOutgoingPaymentDispatcher::lightning_cltv_limit_blocks(1),
        None
    );
    assert_eq!(
        SendOutgoingPaymentDispatcher::lightning_cltv_limit_blocks(599),
        None
    );
    assert_eq!(
        SendOutgoingPaymentDispatcher::lightning_cltv_limit_blocks(600),
        Some(1)
    );
    assert_eq!(
        SendOutgoingPaymentDispatcher::lightning_cltv_limit_blocks(1_200),
        Some(2)
    );
    assert_eq!(
        SendOutgoingPaymentDispatcher::lightning_cltv_limit_blocks(u64::MAX),
        Some(i32::MAX)
    );
}

#[test]
fn test_lnd_unknown_invoice_already_paid_returns_inflight_event() {
    let payment_hash = Hash256::from([45; 32]);
    for msg in ["invoice is already paid", "Invoice is already paid"] {
        let error = tonic::Status::unknown(msg);

        let event =
            SendLightningOutgoingPaymentExecutor::event_for_payment_error(payment_hash, &error)
                .expect("already-paid errors should be tracked as inflight");

        match event {
            CchTrackingEvent::PaymentChanged {
                payment_hash: event_payment_hash,
                source,
                payment_preimage,
                status,
                failure_reason,
            } => {
                assert_eq!(event_payment_hash, payment_hash);
                assert_eq!(source, PaymentSource::Lightning);
                assert_eq!(payment_preimage, None);
                assert_eq!(status, PaymentStatus::Inflight);
                assert_eq!(failure_reason, None);
            }
            CchTrackingEvent::InvoiceChanged { .. } => {
                panic!("payment errors should not produce invoice events")
            }
        }
    }
}

#[test]
fn test_lnd_unknown_payment_in_transition_returns_inflight_event() {
    let payment_hash = Hash256::from([46; 32]);
    let error = tonic::Status::unknown("payment is in transition");

    let event = SendLightningOutgoingPaymentExecutor::event_for_payment_error(payment_hash, &error)
        .expect("in-transition errors should be tracked as inflight");

    match event {
        CchTrackingEvent::PaymentChanged {
            payment_hash: event_payment_hash,
            source,
            payment_preimage,
            status,
            failure_reason,
        } => {
            assert_eq!(event_payment_hash, payment_hash);
            assert_eq!(source, PaymentSource::Lightning);
            assert_eq!(payment_preimage, None);
            assert_eq!(status, PaymentStatus::Inflight);
            assert_eq!(failure_reason, None);
        }
        CchTrackingEvent::InvoiceChanged { .. } => {
            panic!("payment errors should not produce invoice events")
        }
    }
}
