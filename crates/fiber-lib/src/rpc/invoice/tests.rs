use super::{InvoiceBackend, ListInvoicesParams};
use crate::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use crate::store::open_store;
use crate::tests::test_utils::generate_store;
use fiber_json_types::CkbInvoiceStatus as Status;
use fiber_types::Hash256;
use std::time::Duration;

#[test]
fn list_invoices_resumes_after_a_page_without_matches_after_restart() {
    let (store, dir) = generate_store();
    let hash = |n: u32| {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&n.to_be_bytes());
        Hash256::from(bytes)
    };
    let mut invoice = InvoiceBuilder::new(Currency::Fibd)
        .payment_hash(hash(0))
        .build()
        .unwrap();
    for n in 1..=1_001 {
        invoice.data.payment_hash = hash(n);
        store.insert_invoice(invoice.clone(), None).unwrap();
    }
    store
        .update_invoice_status(&hash(1_001), CkbInvoiceStatus::Received)
        .unwrap();
    drop(store);

    let backend = InvoiceBackend::new(open_store(dir.as_ref()).unwrap(), None, None);
    let received = |after| {
        backend
            .list_invoices(ListInvoicesParams {
                statuses: Some(vec![Status::Received]),
                after,
                ..Default::default()
            })
            .unwrap()
    };
    // Scanning the whole store or using the last *match* as the cursor would
    // either exceed the work budget or make the only held invoice unreachable.
    let first = received(None);
    assert!(first.invoices.is_empty());
    assert_eq!(first.last_cursor, Some(hash(1_000).into()));
    let second = received(first.last_cursor);
    assert_eq!(second.invoices.len(), 1);
    assert_eq!(
        Hash256::from(second.invoices[0].invoice.data.payment_hash),
        hash(1_001)
    );
    assert_eq!(second.last_cursor, None);

    for (limit, count) in [(None, 15), (Some(u64::MAX), 500)] {
        let page = backend
            .list_invoices(ListInvoicesParams {
                limit,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.invoices.len(), count);
        assert_eq!(page.last_cursor, Some(hash(count as u32).into()));
    }
}

#[test]
fn list_invoices_filters_on_effective_expiry_only_for_open_invoices() {
    let (store, _dir) = generate_store();
    for (tag, status) in [
        (1, CkbInvoiceStatus::Open),
        (2, CkbInvoiceStatus::Received),
        (3, CkbInvoiceStatus::Paid),
        (4, CkbInvoiceStatus::Cancelled),
    ] {
        let hash = Hash256::from([tag; 32]);
        let mut invoice = InvoiceBuilder::new(Currency::Fibd)
            .payment_hash(hash)
            .expiry_time(Duration::from_secs(1))
            .build()
            .unwrap();
        invoice.data.timestamp = 1;
        store.insert_invoice(invoice, None).unwrap();
        store.update_invoice_status(&hash, status).unwrap();
    }
    let backend = InvoiceBackend::new(store.clone(), None, None);
    for (tag, status) in [
        (1, Status::Expired),
        (2, Status::Received),
        (3, Status::Paid),
        (4, Status::Cancelled),
    ] {
        let page = backend
            .list_invoices(ListInvoicesParams {
                statuses: Some(vec![status]),
                created_at_start: Some(1),
                created_at_end: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.invoices.len(), 1);
        assert_eq!(page.invoices[0].status, status);
        assert_eq!(
            Hash256::from(page.invoices[0].invoice.data.payment_hash),
            Hash256::from([tag; 32])
        );
        assert_eq!(page.last_cursor, None);
    }
    assert_eq!(
        store.get_invoice_status(&[1; 32].into()),
        Some(CkbInvoiceStatus::Open)
    );
}
