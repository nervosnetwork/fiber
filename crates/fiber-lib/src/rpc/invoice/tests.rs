use super::{InvoiceBackend, ListInvoicesParams, SortOrder};
use crate::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use crate::rpc::utils::encode_invoice_list_cursor;
use crate::store::open_store;
use crate::tests::test_utils::generate_store;
use ckb_jsonrpc_types::JsonBytes;
use fiber_json_types::CkbInvoiceStatus as Status;
use fiber_types::Hash256;
use std::time::Duration;

fn hash_from_u32(n: u32) -> Hash256 {
    let mut bytes = [0; 32];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    Hash256::from(bytes)
}

#[test]
fn list_invoices_resumes_after_a_page_without_matches_after_restart() {
    let (store, dir) = generate_store();
    let mut invoice = InvoiceBuilder::new(Currency::Fibd)
        .payment_hash(hash_from_u32(0))
        .build()
        .unwrap();
    for n in 1..=1_001u32 {
        invoice.data.payment_hash = hash_from_u32(n);
        invoice.data.timestamp = n as u128 * 10;
        store.insert_invoice(invoice.clone(), None).unwrap();
    }
    // Oldest invoice (n = 1) is the only Received invoice; default order is desc
    // (newest first: 1_001 down to 1), so page 1 examines 1_001..=2 and returns empty.
    store
        .update_invoice_status(&hash_from_u32(1), CkbInvoiceStatus::Received)
        .unwrap();
    drop(store);

    let backend = InvoiceBackend::new(open_store(dir.as_ref()).unwrap(), None, None);
    let received = |order, after| {
        backend
            .list_invoices(ListInvoicesParams {
                statuses: Some(vec![Status::Received]),
                order,
                after,
                ..Default::default()
            })
            .unwrap()
    };

    // Default desc: first page scans 1_001..=2 (1_000 items), returns empty with cursor at n = 2.
    let first = received(None, None);
    assert!(first.invoices.is_empty());
    assert_eq!(
        first.last_cursor,
        Some(encode_invoice_list_cursor(
            SortOrder::Desc,
            20,
            hash_from_u32(2)
        ))
    );
    let second = received(None, first.last_cursor);
    assert_eq!(second.invoices.len(), 1);
    assert_eq!(
        Hash256::from(second.invoices[0].invoice.data.payment_hash),
        hash_from_u32(1)
    );
    assert_eq!(second.last_cursor, None);

    // Explicit asc: n = 1 is examined first and found immediately.
    let asc_page = received(Some(SortOrder::Asc), None);
    assert_eq!(asc_page.invoices.len(), 1);
    assert_eq!(
        Hash256::from(asc_page.invoices[0].invoice.data.payment_hash),
        hash_from_u32(1)
    );
    // Still 1_000 items scanned (1..=1_000) so cursor stops at n = 1_000.
    assert_eq!(
        asc_page.last_cursor,
        Some(encode_invoice_list_cursor(
            SortOrder::Asc,
            10_000,
            hash_from_u32(1_000)
        ))
    );
    let asc_end = received(Some(SortOrder::Asc), asc_page.last_cursor);
    assert!(asc_end.invoices.is_empty());
    assert_eq!(asc_end.last_cursor, None);

    // Default limit = 15 and capped limit = 500 in default desc order.
    for (limit, count) in [(None, 15u32), (Some(u64::MAX), 500u32)] {
        let page = backend
            .list_invoices(ListInvoicesParams {
                limit,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.invoices.len(), count as usize);
        let expected_first = 1_001;
        let expected_last = 1_001 - count + 1;
        assert_eq!(
            Hash256::from(page.invoices.first().unwrap().invoice.data.payment_hash),
            hash_from_u32(expected_first)
        );
        assert_eq!(
            Hash256::from(page.invoices.last().unwrap().invoice.data.payment_hash),
            hash_from_u32(expected_last)
        );
        assert_eq!(
            page.last_cursor,
            Some(encode_invoice_list_cursor(
                SortOrder::Desc,
                expected_last as u128 * 10,
                hash_from_u32(expected_last)
            ))
        );
    }
}

#[test]
fn list_invoices_orders_by_created_at_with_hash_tie_breaker_and_range_bounds() {
    let (store, _dir) = generate_store();
    let entries = [
        (100u128, hash_from_u32(1)),
        (200, hash_from_u32(2)),
        (200, hash_from_u32(5)),
        (200, hash_from_u32(3)),
        (300, hash_from_u32(4)),
    ];
    for (ts, hash) in entries {
        let mut invoice = InvoiceBuilder::new(Currency::Fibd)
            .payment_hash(hash)
            .build()
            .unwrap();
        invoice.data.timestamp = ts;
        store.insert_invoice(invoice, None).unwrap();
    }

    let backend = InvoiceBackend::new(store, None, None);

    // Default desc order: (300, 4), (200, 5), (200, 3), (200, 2), (100, 1).
    let mut after = None;
    let mut desc_hashes = Vec::new();
    loop {
        let page = backend
            .list_invoices(ListInvoicesParams {
                limit: Some(2),
                after,
                ..Default::default()
            })
            .unwrap();
        desc_hashes.extend(
            page.invoices
                .iter()
                .map(|inv| Hash256::from(inv.invoice.data.payment_hash)),
        );
        after = page.last_cursor;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(
        desc_hashes,
        vec![
            hash_from_u32(4),
            hash_from_u32(5),
            hash_from_u32(3),
            hash_from_u32(2),
            hash_from_u32(1),
        ]
    );

    // Asc order over [200, 200]: (200, 2), (200, 3), (200, 5).
    let mut after = None;
    let mut asc_hashes = Vec::new();
    loop {
        let page = backend
            .list_invoices(ListInvoicesParams {
                created_at_start: Some(200),
                created_at_end: Some(200),
                order: Some(SortOrder::Asc),
                limit: Some(2),
                after,
                ..Default::default()
            })
            .unwrap();
        asc_hashes.extend(
            page.invoices
                .iter()
                .map(|inv| Hash256::from(inv.invoice.data.payment_hash)),
        );
        after = page.last_cursor;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(
        asc_hashes,
        vec![hash_from_u32(2), hash_from_u32(3), hash_from_u32(5)]
    );

    // Cursor validation: malformed length, unknown version, and mismatched order must fail.
    let err_len = backend
        .list_invoices(ListInvoicesParams {
            after: Some(JsonBytes::from_vec(vec![0u8; 32])),
            ..Default::default()
        })
        .err()
        .expect("32-byte legacy hash cursor must be rejected");
    assert!(err_len.message().contains("unexpected byte length"));

    let asc_cursor = encode_invoice_list_cursor(SortOrder::Asc, 200, hash_from_u32(2));
    let err_order = backend
        .list_invoices(ListInvoicesParams {
            order: Some(SortOrder::Desc),
            after: Some(asc_cursor),
            ..Default::default()
        })
        .err()
        .expect("asc cursor must be rejected for desc query");
    assert!(err_order.message().contains("sort order"));

    let mut bad_version = encode_invoice_list_cursor(SortOrder::Desc, 200, hash_from_u32(2))
        .as_bytes()
        .to_vec();
    bad_version[0] = 99;
    let err_ver = backend
        .list_invoices(ListInvoicesParams {
            after: Some(JsonBytes::from_vec(bad_version)),
            ..Default::default()
        })
        .err()
        .expect("unsupported cursor version must be rejected");
    assert!(err_ver.message().contains("unsupported cursor version"));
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
                limit: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.invoices.len(), 1);
        assert_eq!(page.invoices[0].status, status);
        assert_eq!(
            Hash256::from(page.invoices[0].invoice.data.payment_hash),
            Hash256::from([tag; 32])
        );
        assert_eq!(
            page.last_cursor, None,
            "exact-limit final filtered page must return None cursor when range is exhausted"
        );
    }
    let exact_all = backend
        .list_invoices(ListInvoicesParams {
            limit: Some(4),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(exact_all.invoices.len(), 4);
    assert_eq!(
        exact_all.last_cursor, None,
        "exact-limit final unfiltered page must return None cursor when range is exhausted"
    );
    assert_eq!(
        store.get_invoice_status(&[1; 32].into()),
        Some(CkbInvoiceStatus::Open)
    );
}
