#![allow(clippy::needless_range_loop)]
use crate::fiber::config::DEFAULT_COMMITMENT_DELAY_EPOCHS;
use crate::fiber::CloseFlags;
use crate::fiber::FeatureVector;
use crate::gen_rand_sha256_hash;
use crate::invoice::CkbInvoice;
use crate::rpc::channel::{ChannelState, ShutdownChannelParams};
use crate::rpc::config::RpcConfig;
use crate::rpc::invoice::Attribute;
use crate::tests::*;
use crate::{
    fiber::Hash256,
    rpc::{
        channel::{
            AbandonChannelParams, AcceptChannelParams, AcceptChannelResult, Channel,
            Hash256 as JsonHash256, ListChannelsParams, ListChannelsResult, OpenChannelParams,
            OpenChannelResult,
        },
        graph::{GraphNodesParams, GraphNodesResult},
        invoice::{InvoiceParams, InvoiceResult, NewInvoiceParams},
        payment::{GetPaymentCommandParams, GetPaymentCommandResult},
        peer::{ConnectPeerParams, DisconnectPeerParams, ListPeersResult},
    },
    NetworkServiceEvent,
};
use biscuit_auth::macros::biscuit;
use biscuit_auth::{KeyPair, PrivateKey};
use ckb_types::core::EpochNumberWithFraction;
use ckb_types::packed::Script;
use fiber_json_types::info::NodeInfoResult;
use std::str::FromStr;

fn rpc_config_with_auth() -> (RpcConfig, KeyPair) {
    let root = KeyPair::new();
    let mut config = gen_rpc_config();
    config.biscuit_public_key = Some(root.public().to_string());
    (config, root)
}

async fn invoice_rpc_node() -> NetworkNode {
    NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("list-invoices".to_owned()))
            .base_dir_prefix("test-list-invoices-")
            .rpc_config(Some(gen_rpc_config()))
            .build(),
    )
    .await
}

#[tokio::test]
async fn test_list_invoices_rejects_invalid_filters() {
    use serde_json::json;

    let node = invoice_rpc_node().await;
    for (params, expected) in [
        (json!({"limit": "0x0"}), "limit must be positive"),
        (json!({"statuses": []}), "statuses must not be empty"),
        (
            json!({"created_at_start": "0x2", "created_at_end": "0x1"}),
            "created_at_start must not exceed created_at_end",
        ),
        (json!({"status": "Open"}), "unknown field"),
    ] {
        let err = node
            .send_rpc_request_raw("list_invoices", params)
            .await
            .unwrap_err();
        assert!(err.contains(expected), "{err}");
    }
}

#[tokio::test]
async fn test_list_invoices_filters_before_paging_and_matches_get_invoice() {
    use crate::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
    use serde_json::json;

    let node = invoice_rpc_node().await;
    // Deliberately insert out of order. Neither open nor held invoices need a live TLC.
    for (tag, timestamp, status) in [
        (4, 200, CkbInvoiceStatus::Received),
        (1, 99, CkbInvoiceStatus::Open),
        (3, 150, CkbInvoiceStatus::Paid),
        (2, 100, CkbInvoiceStatus::Open),
        (5, 201, CkbInvoiceStatus::Open),
    ] {
        let hash = Hash256::from([tag; 32]);
        let mut invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(1000))
            .payment_hash(hash)
            .build()
            .unwrap();
        invoice.data.timestamp = timestamp;
        node.store.insert_invoice(invoice, None).unwrap();
        node.store.update_invoice_status(&hash, status).unwrap();
    }
    // Default order is desc (newest first: tag 4 @ ts=200, then tag 2 @ ts=100).
    for (order, expected_tags) in [(None, [4u8, 2]), (Some("asc"), [2u8, 4])] {
        let mut params = json!({
            "statuses": ["Open", "Received"],
            "created_at_start": "0x64",
            "created_at_end": "0xc8",
            "limit": "0x1",
        });
        if let Some(order) = order {
            params["order"] = json!(order);
        }
        for (idx, tag) in expected_tags.into_iter().enumerate() {
            let page = node
                .send_rpc_request_raw("list_invoices", &params)
                .await
                .unwrap();
            let hash = Hash256::from([tag; 32]);
            let expected = node
                .send_rpc_request_raw(
                    "get_invoice",
                    InvoiceParams {
                        payment_hash: hash.into(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(page["invoices"], json!([expected]));
            if idx + 1 < expected_tags.len() {
                assert!(
                    page["last_cursor"]
                        .as_str()
                        .is_some_and(|cursor| cursor.starts_with("0x")),
                    "expected opaque hex cursor on non-final page, got {:?}",
                    page["last_cursor"]
                );
                params["after"] = page["last_cursor"].clone();
            } else {
                assert_eq!(
                    page["last_cursor"],
                    json!(null),
                    "exact-limit final page must return null last_cursor when exhausted"
                );
            }
        }
    }
}

#[tokio::test]
async fn test_list_payments_filters_effective_status_with_cursor() {
    use crate::fiber::config::DEFAULT_TLC_EXPIRY_DELTA;
    use crate::fiber::graph::NetworkGraphStateStore;
    use crate::fiber::payment::{PaymentSessionExt, SendPaymentDataBuilder};
    use fiber_json_types::{
        ListPaymentsParams, ListPaymentsResult, PaymentStatus as JsonPaymentStatus,
    };
    use fiber_types::{PaymentHopData, PaymentSession};

    let node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("list-payments-status".to_owned()))
            .base_dir_prefix("test-list-payments-status-")
            .rpc_config(Some(gen_rpc_config()))
            .build(),
    )
    .await;
    let target = gen_rand_fiber_public_key();
    for tag in 1..=8u8 {
        let hash = Hash256::from([tag; 32]);
        let request = SendPaymentDataBuilder::new(target, 100, hash)
            .max_fee_amount(Some(1000))
            .build()
            .unwrap();
        let mut session = PaymentSession::new_session(&node.store, request, 1);
        session.created_at = tag as u64 * 1_000;
        node.store.insert_payment_session(session.clone());
        if tag % 2 == 1 {
            let mut attempt = session.new_attempt(
                1,
                node.pubkey,
                target,
                vec![PaymentHopData {
                    amount: 100,
                    expiry: DEFAULT_TLC_EXPIRY_DELTA,
                    ..Default::default()
                }],
            );
            attempt.set_inflight_status();
            node.store.insert_attempt(attempt);
        }
    }
    // Default order is desc (newest first: 8 down to 1).
    for (status, tags) in [
        (JsonPaymentStatus::Created, [8, 6, 4, 2]),
        (JsonPaymentStatus::Inflight, [7, 5, 3, 1]),
    ] {
        let mut after = None;
        let chunks: Vec<&[u8]> = tags.chunks(2).collect();
        for (idx, expected) in chunks.iter().enumerate() {
            let result: ListPaymentsResult = node
                .send_rpc_request(
                    "list_payments",
                    ListPaymentsParams {
                        statuses: Some(vec![status]),
                        limit: Some(2),
                        after: after.take(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                result
                    .payments
                    .iter()
                    .map(|payment| Hash256::from(payment.payment_hash))
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .map(|&tag| Hash256::from([tag; 32]))
                    .collect::<Vec<_>>()
            );
            assert!(result
                .payments
                .iter()
                .all(|payment| payment.status == status));
            if idx + 1 < chunks.len() {
                assert!(result.last_cursor.is_some());
                after = result.last_cursor;
            } else {
                assert!(
                    result.last_cursor.is_none(),
                    "exact-limit final page must return null last_cursor when exhausted"
                );
            }
        }
    }

    // Exact-limit unfiltered page (limit == total payments) also detects EOF immediately.
    let exact_all: ListPaymentsResult = node
        .send_rpc_request(
            "list_payments",
            ListPaymentsParams {
                limit: Some(8),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(exact_all.payments.len(), 8);
    assert!(exact_all.last_cursor.is_none());

    // Deprecated `status` field and other unknown fields must fail fast.
    let unknown_err = node
        .send_rpc_request_raw("list_payments", serde_json::json!({"status": "Created"}))
        .await
        .unwrap_err();
    assert!(unknown_err.contains("unknown field"), "{unknown_err}");

    // Unified u128 timestamp bounds (> u64::MAX) work consistently with list_invoices.
    let wide_end: ListPaymentsResult = node
        .send_rpc_request(
            "list_payments",
            ListPaymentsParams {
                created_at_end: Some(u64::MAX as u128 + 1),
                limit: Some(8),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(wide_end.payments.len(), 8);
    assert!(wide_end.last_cursor.is_none());

    let beyond_u64_start: ListPaymentsResult = node
        .send_rpc_request(
            "list_payments",
            ListPaymentsParams {
                created_at_start: Some(u64::MAX as u128 + 1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(beyond_u64_start.payments.is_empty());
    assert!(beyond_u64_start.last_cursor.is_none());

    // Multi-status + created_at range + ascending order.
    let asc_range: ListPaymentsResult = node
        .send_rpc_request(
            "list_payments",
            ListPaymentsParams {
                statuses: Some(vec![
                    JsonPaymentStatus::Created,
                    JsonPaymentStatus::Inflight,
                ]),
                created_at_start: Some(3_000),
                created_at_end: Some(6_000),
                order: Some(fiber_json_types::SortOrder::Asc),
                limit: Some(10),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        asc_range
            .payments
            .iter()
            .map(|p| Hash256::from(p.payment_hash))
            .collect::<Vec<_>>(),
        vec![
            Hash256::from([3; 32]),
            Hash256::from([4; 32]),
            Hash256::from([5; 32]),
            Hash256::from([6; 32]),
        ]
    );
    assert!(asc_range.last_cursor.is_none());

    // Passing a desc cursor to an asc query must be rejected.
    let desc_page: ListPaymentsResult = node
        .send_rpc_request(
            "list_payments",
            ListPaymentsParams {
                limit: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let err = node
        .send_rpc_request::<_, ListPaymentsResult>(
            "list_payments",
            ListPaymentsParams {
                order: Some(fiber_json_types::SortOrder::Asc),
                after: desc_page.last_cursor,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("sort order"), "{err}");

    // Empty statuses, limit=0, and inverted time range must be rejected.
    for bad_params in [
        ListPaymentsParams {
            statuses: Some(vec![]),
            ..Default::default()
        },
        ListPaymentsParams {
            limit: Some(0),
            ..Default::default()
        },
        ListPaymentsParams {
            created_at_start: Some(5_000),
            created_at_end: Some(4_000),
            ..Default::default()
        },
    ] {
        assert!(node
            .send_rpc_request::<_, ListPaymentsResult>("list_payments", bad_params)
            .await
            .is_err());
    }

    assert_eq!(
        node.store
            .get_persisted_payment_status(Hash256::from([1; 32])),
        Some(fiber_types::PaymentStatus::Created)
    );
}

#[tokio::test]
async fn test_rpc_basic() {
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
        ],
        2,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let res: ListChannelsResult = node_0
        .send_rpc_request(
            "list_channels",
            ListChannelsParams {
                pubkey: None,
                include_closed: None,
                only_pending: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(res.channels.len(), 2);
    // Both channels are established, so a pending listing must not report them.
    let pending: ListChannelsResult = node_0
        .send_rpc_request(
            "list_channels",
            ListChannelsParams {
                pubkey: None,
                include_closed: None,
                only_pending: Some(true),
            },
        )
        .await
        .unwrap();
    assert!(
        pending.channels.is_empty(),
        "established channels must not be listed as pending: {pending:?}"
    );
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let payment = node_0
        .send_payment_keysend(&node_1, 1000, false)
        .await
        .unwrap();

    let payment_hash = payment.payment_hash;
    node_0.wait_until_success(payment_hash).await;

    let payment: GetPaymentCommandResult = node_0
        .send_rpc_request(
            "get_payment",
            GetPaymentCommandParams {
                payment_hash: payment_hash.into(),
                tenant_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(payment.payment_hash, payment_hash.into());

    let new_invoice_params = NewInvoiceParams {
        amount: 1000,
        description: Some("test".to_string()),
        currency: fiber_json_types::Currency::Fibd,
        expiry: Some(322),
        fallback_address: None,
        final_expiry_delta: Some(900000 + 1234),
        udt_type_script: Some(Script::default().into()),
        payment_preimage: Some(Hash256::default().into()),
        payment_hash: None,
        hash_algorithm: Some(fiber_json_types::HashAlgorithm::CkbHash),
        allow_mpp: Some(true),
        allow_trampoline_routing: Some(true),
    };

    // node0 generate a invoice
    let invoice_res: InvoiceResult = node_0
        .send_rpc_request("new_invoice", new_invoice_params)
        .await
        .unwrap();

    let ckb_invoice = invoice_res.invoice.clone();
    let invoice_payment_hash = ckb_invoice.data.payment_hash;
    let internal_ckb_invoice: CkbInvoice = invoice_res.invoice_address.parse().unwrap();
    assert!(internal_ckb_invoice.payment_secret().is_some());
    assert!(ckb_invoice.data.attrs.iter().any(|attr| {
        if let Attribute::Feature(fv) = attr {
            *fv == ["BASIC_MPP_OPTIONAL", "TRAMPOLINE_ROUTING_OPTIONAL"]
        } else {
            false
        }
    }));

    let get_invoice_res: InvoiceResult = node_0
        .send_rpc_request(
            "get_invoice",
            InvoiceParams {
                payment_hash: invoice_payment_hash,
            },
        )
        .await
        .unwrap();

    assert_eq!(
        get_invoice_res.invoice.data.payment_hash,
        invoice_payment_hash
    );

    let raw_response = node_0
        .send_rpc_request_raw(
            "get_invoice",
            InvoiceParams {
                payment_hash: invoice_payment_hash,
            },
        )
        .await
        .unwrap();
    eprintln!("Raw RPC response: {}", raw_response);
    assert!(raw_response.to_string().contains("BASIC_MPP_OPTIONAL"));

    let new_invoice_params = NewInvoiceParams {
        amount: 1000,
        description: Some("test".to_string()),
        currency: fiber_json_types::Currency::Fibd,
        expiry: Some(322),
        fallback_address: None,
        final_expiry_delta: Some(900000 + 1234),
        udt_type_script: Some(Script::default().into()),
        payment_preimage: Some(gen_rand_sha256_hash().into()),
        payment_hash: None,
        hash_algorithm: Some(fiber_json_types::HashAlgorithm::CkbHash),
        allow_mpp: Some(false),
        allow_trampoline_routing: Some(false),
    };

    // node0 generate a invoice
    let invoice_res: InvoiceResult = node_0
        .send_rpc_request("new_invoice", new_invoice_params)
        .await
        .unwrap();

    let internal_ckb_invoice: CkbInvoice = invoice_res.invoice_address.parse().unwrap();
    assert!(internal_ckb_invoice.payment_secret().is_none());
    assert!(internal_ckb_invoice.data.attrs.iter().any(|attr| {
        if let crate::invoice::Attribute::Feature(fv) = attr {
            fv.is_empty()
        } else {
            false
        }
    }));
}

#[tokio::test]
async fn test_rpc_list_peers() {
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
        ],
        2,
        Some(gen_rpc_config()),
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");

    let list_peers: ListPeersResult = node_0.send_rpc_request("list_peers", ()).await.unwrap();
    assert_eq!(list_peers.peers.len(), 1);
    assert_eq!(list_peers.peers[0].pubkey, node_1.pubkey.into());
    let node_1_pubkey = list_peers.peers[0].pubkey;

    let _res: () = node_0
        .send_rpc_request(
            "disconnect_peer",
            crate::rpc::peer::DisconnectPeerParams {
                pubkey: node_1_pubkey,
            },
        )
        .await
        .unwrap();

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let list_peers: ListPeersResult = node_0.send_rpc_request("list_peers", ()).await.unwrap();
    assert_eq!(list_peers.peers.len(), 0);

    let _res: () = node_0
        .send_rpc_request(
            "connect_peer",
            ConnectPeerParams {
                address: None,
                pubkey: Some(node_1_pubkey),
                save: Some(false),
                addr_type: None,
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let list_peers: ListPeersResult = node_0.send_rpc_request("list_peers", ()).await.unwrap();
    assert_eq!(list_peers.peers.len(), 1);
    assert_eq!(list_peers.peers[0].pubkey, node_1.pubkey.into());

    let mut node_3 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some(format!("node-{}", 3)))
            .base_dir_prefix(&format!("test-fnn-node-{}-", 3))
            .rpc_config(Some(gen_rpc_config()))
            .build(),
    )
    .await;

    let list_peers: ListPeersResult = node_3.send_rpc_request("list_peers", ()).await.unwrap();
    assert_eq!(list_peers.peers.len(), 0);

    node_0.connect_to(&mut node_3).await;
    let list_peers: ListPeersResult = node_3.send_rpc_request("list_peers", ()).await.unwrap();
    assert_eq!(list_peers.peers.len(), 1);
    assert_eq!(list_peers.peers[0].pubkey, node_0.pubkey.into());

    let list_peers: ListPeersResult = node_0.send_rpc_request("list_peers", ()).await.unwrap();
    assert_eq!(list_peers.peers.len(), 2);
    dbg!("list_peers: {:?}", &list_peers);
    assert!(list_peers
        .peers
        .iter()
        .any(|p| p.pubkey == node_1.pubkey.into()));
    assert!(list_peers
        .peers
        .iter()
        .any(|p| p.pubkey == node_3.pubkey.into()));
}

#[tokio::test]
async fn test_rpc_graph() {
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
        ],
        2,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let graph_nodes: GraphNodesResult = node_0
        .send_rpc_request(
            "graph_nodes",
            GraphNodesParams {
                limit: None,
                after: None,
            },
        )
        .await
        .unwrap();

    eprintln!("Graph nodes: {:#?}", graph_nodes);

    assert!(!graph_nodes.nodes.is_empty());
    assert!(graph_nodes
        .nodes
        .iter()
        .any(|n| n.pubkey == node_1.pubkey.into()));
    assert!(graph_nodes
        .nodes
        .iter()
        .all(|n| n.version == *env!("CARGO_PKG_VERSION")));
    assert!(!graph_nodes.nodes[0].features.is_empty());
}

#[tokio::test]
async fn test_rpc_shutdown_channels() {
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
        ],
        2,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, _node_1] = nodes.try_into().expect("2 nodes");

    let list_channels: ListChannelsResult = node_0
        .send_rpc_request(
            "list_channels",
            ListChannelsParams {
                pubkey: None,
                include_closed: None,
                only_pending: None,
            },
        )
        .await
        .unwrap();
    eprintln!("List channels: {:#?}", list_channels);
    assert_eq!(list_channels.channels.len(), 2);
    assert!(
        list_channels
            .channels
            .iter()
            .all(|channel| channel.channel_features.0 == 1),
        "list_channels must report the V2 channel features"
    );
    let channel_id = list_channels.channels[0].channel_id;

    let _res: () = node_0
        .send_rpc_request(
            "shutdown_channel",
            ShutdownChannelParams {
                channel_id,
                close_script: None,
                fee_rate: None,
                force: None,
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let list_channels: ListChannelsResult = node_0
        .send_rpc_request(
            "list_channels",
            ListChannelsParams {
                pubkey: None,
                include_closed: Some(true),
                only_pending: None,
            },
        )
        .await
        .unwrap();
    eprintln!("List channels: {:#?}", list_channels);
    assert_eq!(list_channels.channels.len(), 2);
    let status = list_channels
        .channels
        .iter()
        .find(|c| c.channel_id == channel_id)
        .expect("channel should exist")
        .state;
    eprintln!("Channel status: {:?}", status);
    assert!(matches!(
        status,
        ChannelState::Closed(flags) if flags.0 == CloseFlags::COOPERATIVE.bits()
    ));

    // test force close

    let channel_id = list_channels.channels[1].channel_id;
    let _res: () = node_0
        .send_rpc_request(
            "shutdown_channel",
            ShutdownChannelParams {
                channel_id,
                close_script: None,
                fee_rate: None,
                force: Some(true),
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let list_channels: ListChannelsResult = node_0
        .send_rpc_request(
            "list_channels",
            ListChannelsParams {
                pubkey: None,
                include_closed: Some(true),
                only_pending: None,
            },
        )
        .await
        .unwrap();
    eprintln!("List channels: {:#?}", list_channels);
    assert_eq!(list_channels.channels.len(), 2);
    let status = list_channels
        .channels
        .iter()
        .find(|c| c.channel_id == channel_id)
        .expect("channel should exist")
        .state;
    eprintln!("Channel status: {:?}", status);
    assert!(matches!(
        status,
        ChannelState::Closed(flags) if CloseFlags::from_bits_truncate(flags.0).contains(CloseFlags::UNCOOPERATIVE_LOCAL)
    ));
}

#[tokio::test]
async fn test_rpc_node_info() {
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
        ],
        2,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, _node_1] = nodes.try_into().expect("2 nodes");

    let node_info: NodeInfoResult = node_0.send_rpc_request("node_info", ()).await.unwrap();
    eprintln!("Node info: {:#?}", node_info);
    let version = env!("CARGO_PKG_VERSION").to_string();
    assert_eq!(node_info.version, version);
    assert_eq!(node_info.default_funding_lock_script, Default::default());
    assert!(node_info.synced_to_graph.is_some());
}

/// Test that pubkey in node_info RPC and payee_public_key in invoice RPC
/// have the same JSON format (both without "0x" prefix).
#[tokio::test]
async fn test_rpc_pubkey_and_payee_public_key_same_format() {
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[(
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                node_b_funding_amount: MIN_RESERVED_CKB,
                ..Default::default()
            },
        )],
        2,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, _node_1] = nodes.try_into().expect("2 nodes");

    // Get node_info raw response
    let node_info_raw = node_0.send_rpc_request_raw("node_info", ()).await.unwrap();
    let pubkey = node_info_raw["pubkey"]
        .as_str()
        .expect("pubkey should be a string");

    // Create an invoice and get raw response
    let new_invoice_params = NewInvoiceParams {
        amount: 1000,
        description: Some("test".to_string()),
        currency: fiber_json_types::Currency::Fibd,
        expiry: Some(322),
        fallback_address: None,
        final_expiry_delta: None,
        udt_type_script: None,
        payment_preimage: Some(gen_rand_sha256_hash().into()),
        payment_hash: None,
        hash_algorithm: None,
        allow_mpp: None,
        allow_trampoline_routing: None,
    };

    let invoice_raw = node_0
        .send_rpc_request_raw("new_invoice", new_invoice_params)
        .await
        .unwrap();

    // Find PayeePublicKey in attrs
    let attrs = invoice_raw["invoice"]["data"]["attrs"]
        .as_array()
        .expect("attrs should be an array");
    let payee_public_key = attrs
        .iter()
        .find_map(|attr| attr.get("payee_public_key").and_then(|v| v.as_str()))
        .expect("payee_public_key should exist in attrs");

    // Both should have the same format (without "0x" prefix)
    assert_eq!(
        pubkey, payee_public_key,
        "pubkey and payee_public_key should have the same format.\n\
         pubkey: {}\n\
         payee_public_key: {}",
        pubkey, payee_public_key
    );

    // Verify neither has "0x" prefix
    assert!(
        !pubkey.starts_with("0x"),
        "pubkey should not have 0x prefix, got: {}",
        pubkey
    );
    assert!(
        !payee_public_key.starts_with("0x"),
        "payee_public_key should not have 0x prefix, got: {}",
        payee_public_key
    );
}

#[tokio::test]
async fn test_rpc_basic_with_auth() {
    init_tracing();
    let (rpc_config, auth_root) = rpc_config_with_auth();
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
        ],
        2,
        Some(rpc_config),
    )
    .await;
    let [mut node_0, mut node_1] = nodes.try_into().expect("2 nodes");

    // sign a token with read node permission
    let token = {
        let biscuit = biscuit!(
            r#"
                read("channels");
                read("payments");
                write("payments");
                read("invoices");
                write("invoices");
    "#
        )
        .build(&auth_root)
        .unwrap();

        biscuit.to_base64().unwrap()
    };

    node_0.set_auth_token(token.clone());
    node_1.set_auth_token(token);

    let res: ListChannelsResult = node_0
        .send_rpc_request(
            "list_channels",
            ListChannelsParams {
                pubkey: None,
                include_closed: None,
                only_pending: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(res.channels.len(), 2);
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let payment = node_0
        .send_payment_keysend(&node_1, 1000, false)
        .await
        .unwrap();

    let payment_hash = payment.payment_hash;
    node_0.wait_until_success(payment_hash).await;

    let payment: GetPaymentCommandResult = node_0
        .send_rpc_request(
            "get_payment",
            GetPaymentCommandParams {
                payment_hash: payment_hash.into(),
                tenant_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(payment.payment_hash, payment_hash.into());

    // node0 generate a invoice
    let invoice_res: InvoiceResult = node_0
        .send_rpc_request(
            "new_invoice",
            NewInvoiceParams {
                amount: 1000,
                description: Some("test".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                expiry: Some(322),
                fallback_address: None,
                final_expiry_delta: Some(900000 + 1234),
                udt_type_script: Some(Script::default().into()),
                payment_preimage: Some(Hash256::default().into()),
                payment_hash: None,
                hash_algorithm: Some(fiber_json_types::HashAlgorithm::CkbHash),
                allow_mpp: None,
                allow_trampoline_routing: None,
            },
        )
        .await
        .unwrap();

    let invoice_payment_hash = invoice_res.invoice.data.payment_hash;
    let get_invoice_res: InvoiceResult = node_0
        .send_rpc_request(
            "get_invoice",
            InvoiceParams {
                payment_hash: invoice_payment_hash,
            },
        )
        .await
        .unwrap();

    assert_eq!(
        get_invoice_res.invoice.data.payment_hash,
        invoice_payment_hash
    );
}

#[tokio::test]
async fn test_rpc_auth_without_token() {
    let (rpc_config, _auth_root) = rpc_config_with_auth();

    let node_0 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-0".to_string()))
            .base_dir_prefix("test-fnn-node-0-")
            .rpc_config(Some(rpc_config))
            .build(),
    )
    .await;

    let rpc_res: Result<ListPeersResult, String> = node_0.send_rpc_request("list_peers", ()).await;
    assert!(rpc_res.is_err());
    assert!(rpc_res.unwrap_err().to_string().contains("Unauthorized"));
}

#[tokio::test]
async fn test_rpc_auth_with_token() {
    let (rpc_config, auth_root) = rpc_config_with_auth();

    // sign a token with read node permission
    let token = {
        let biscuit = biscuit!(
            r#"
                read("peers");
    "#
        )
        .build(&auth_root)
        .unwrap();

        biscuit.to_base64().unwrap()
    };

    let mut node_0 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-0".to_string()))
            .base_dir_prefix("test-fnn-node-0-")
            .rpc_config(Some(rpc_config))
            .build(),
    )
    .await;

    dbg!(hex::encode(&token));
    node_0.set_auth_token(token);

    let rpc_res: ListPeersResult = node_0.send_rpc_request("list_peers", ()).await.unwrap();
    assert_eq!(rpc_res.peers.len(), 0);
}

#[tokio::test]
async fn test_rpc_auth_with_invalid_token() {
    let (rpc_config, _auth_root) = rpc_config_with_auth();

    // sign a token with read node permission
    let token = {
        let invalid_root = KeyPair::new();
        let biscuit = biscuit!(
            r#"
                read("peers");
    "#
        )
        .build(&invalid_root)
        .unwrap();

        biscuit.to_base64().unwrap()
    };

    let mut node_0 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-0".to_string()))
            .base_dir_prefix("test-fnn-node-0-")
            .rpc_config(Some(rpc_config))
            .build(),
    )
    .await;

    dbg!(hex::encode(&token));
    node_0.set_auth_token(token);

    let rpc_res: Result<ListPeersResult, String> = node_0.send_rpc_request("list_peers", ()).await;
    assert!(rpc_res.is_err());
    assert!(rpc_res.unwrap_err().to_string().contains("Unauthorized"));
}

#[tokio::test]
async fn test_rpc_auth_with_wrong_permission() {
    let (rpc_config, auth_root) = rpc_config_with_auth();

    // sign a token with read node permission
    let token = {
        let biscuit = biscuit!(
            r#"
                read("channels");
    "#
        )
        .build(&auth_root)
        .unwrap();

        biscuit.to_base64().unwrap()
    };

    let mut node_0 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-0".to_string()))
            .base_dir_prefix("test-fnn-node-0-")
            .rpc_config(Some(rpc_config))
            .build(),
    )
    .await;

    node_0.set_auth_token(token);

    let rpc_res: Result<ListPeersResult, String> = node_0.send_rpc_request("list_peers", ()).await;
    assert!(rpc_res.is_err());
    assert!(rpc_res.unwrap_err().to_string().contains("Unauthorized"));
}

#[tokio::test]
async fn test_rpc_auth_with_fixed_token() {
    const PUBLIC_KEY: &str =
        "ed25519/17b172749be74276f0ed35a5d0685752684a3c5722114bba447a2f301136db79";
    const PRIVATE_KEY: &str =
        "ed25519-private/89d6c88919e5ca326fbb8d1cbef406df08c0620575376651d53008762dc81f45";

    let mut rpc_config = gen_rpc_config();
    rpc_config.biscuit_public_key = Some(PUBLIC_KEY.to_string());

    let pk = PrivateKey::from_str(PRIVATE_KEY).unwrap();
    let auth_root = KeyPair::from(&pk);

    // sign a token with read node permission
    let token = {
        let biscuit = biscuit!(
            r#"
                read("peers");
    "#
        )
        .build(&auth_root)
        .unwrap();

        biscuit.to_base64().unwrap()
    };

    let mut node_0 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-0".to_string()))
            .base_dir_prefix("test-fnn-node-0-")
            .rpc_config(Some(rpc_config))
            .build(),
    )
    .await;

    node_0.set_auth_token(token);

    let rpc_res: ListPeersResult = node_0.send_rpc_request("list_peers", ()).await.unwrap();
    assert_eq!(rpc_res.peers.len(), 0);
}

#[tokio::test]
async fn test_rpc_shutdown_following_disconnect() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    // Keep the connectivity regression runnable on hosts without IPv6 loopback.
    let mut rpc_config = gen_rpc_config();
    rpc_config.listening_addr = Some("127.0.0.1:0".to_owned());
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[(
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        )],
        2,
        Some(rpc_config),
    )
    .await;
    let [mut node_0, mut node_1] = nodes.try_into().expect("2 nodes");

    node_1.stop().await;

    node_0
        .expect_event(|event| match event {
            NetworkServiceEvent::PeerDisConnected(pubkey, _) => {
                assert_eq!(pubkey, &node_1.pubkey);
                true
            }
            _ => false,
        })
        .await;
    node_0
        .expect_event(|event| match event {
            NetworkServiceEvent::ChannelOffline(pubkey, channel_id, _) => {
                assert_eq!(pubkey, &node_1.pubkey);
                assert_eq!(channel_id, &channels[0]);
                true
            }
            _ => false,
        })
        .await;

    let res: Result<(), String> = node_0
        .send_rpc_request(
            "shutdown_channel",
            ShutdownChannelParams {
                close_script: Some(Script::default().into()),
                channel_id: channels[0].into(),
                fee_rate: Some(1000),
                force: Some(false),
            },
        )
        .await;

    let err = res.expect_err("normal shutdown should be rejected while peer is offline");
    assert!(
        err.contains("peer is offline"),
        "unexpected shutdown error after disconnect: {err}"
    );

    let state = node_0.get_channel_actor_state(channels[0]);
    assert!(
        matches!(state.state, fiber_types::ChannelState::ChannelReady),
        "rejected normal shutdown must not move channel to {:?}",
        state.state
    );
    assert_eq!(
        state.connectivity_state,
        crate::fiber::ChannelConnectivityState::Offline
    );

    node_0.restart().await;
    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;

    let state = node_0.get_channel_actor_state(channels[0]);
    assert!(
        matches!(state.state, fiber_types::ChannelState::ChannelReady),
        "restarted channel should not be stuck in {:?}",
        state.state
    );
    assert_eq!(
        state.connectivity_state,
        crate::fiber::ChannelConnectivityState::Offline
    );

    let res: Result<(), String> = node_0
        .send_rpc_request(
            "shutdown_channel",
            ShutdownChannelParams {
                close_script: None,
                channel_id: channels[0].into(),
                fee_rate: None,
                force: Some(true),
            },
        )
        .await;
    res.expect("force shutdown should still be accepted while peer is offline");
}

#[tokio::test]
async fn test_rpc_feature_check() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[(
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        )],
        2,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, _node_1] = nodes.try_into().expect("2 nodes");

    let invoice_params = NewInvoiceParams {
        amount: 1000,
        description: Some("test".to_string()),
        currency: fiber_json_types::Currency::Fibd,
        expiry: Some(322),
        fallback_address: None,
        final_expiry_delta: Some(900000 + 1234),
        udt_type_script: Some(Script::default().into()),
        payment_preimage: Some(Hash256::default().into()),
        payment_hash: None,
        hash_algorithm: Some(fiber_json_types::HashAlgorithm::CkbHash),
        allow_mpp: Some(true),
        allow_trampoline_routing: Some(true),
    };
    let invoice_res: Result<InvoiceResult, String> = node_0
        .send_rpc_request("new_invoice", invoice_params.clone())
        .await;

    assert!(invoice_res.is_ok());

    let mut node_feature = FeatureVector::default();
    node_feature.unset_basic_mpp_optional();
    node_0.update_node_features(node_feature.clone()).await;

    let invoice_res: Result<InvoiceResult, String> = node_0
        .send_rpc_request("new_invoice", invoice_params.clone())
        .await;

    assert!(invoice_res.is_err());

    node_feature.set_basic_mpp_required();
    node_feature.unset_trampoline_routing_optional();
    node_0.update_node_features(node_feature).await;
    let invoice_res: Result<InvoiceResult, String> =
        node_0.send_rpc_request("new_invoice", invoice_params).await;
    assert!(invoice_res.is_err());
}

#[tokio::test]
async fn test_rpc_cors_headers() {
    use hyper::Request;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    // Create a node with RPC and CORS enabled
    let mut rpc_config = gen_rpc_config();
    rpc_config.cors_enabled = true; // Enable CORS for this test

    let node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-cors-test".to_string()))
            .base_dir_prefix("test-fnn-node-cors-")
            .rpc_config(Some(rpc_config))
            .build(),
    )
    .await;

    // Get the RPC server address
    let rpc_addr = node
        .rpc_server
        .as_ref()
        .map(|(_, addr)| addr)
        .expect("RPC server should be running");

    let client = Client::builder(TokioExecutor::new()).build_http();

    // Test 1: Regular POST request should have CORS headers
    let req = Request::builder()
        .method("POST")
        .uri(format!("http://{}", rpc_addr))
        .header("Content-Type", "application/json")
        .body(String::from(
            r#"{"jsonrpc":"2.0","method":"node_info","params":[],"id":1}"#,
        ))
        .expect("Failed to build request");

    let response = client.request(req).await.expect("Failed to send request");

    // Check CORS headers in response
    assert!(
        response
            .headers()
            .contains_key("access-control-allow-origin"),
        "Response should contain Access-Control-Allow-Origin header"
    );
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "*",
        "Access-Control-Allow-Origin should be '*'"
    );

    // Test 2: OPTIONS preflight request should be handled
    let preflight_req = Request::builder()
        .method("OPTIONS")
        .uri(format!("http://{}", rpc_addr))
        .header("Origin", "http://example.com")
        .header("Access-Control-Request-Method", "POST")
        .header("Access-Control-Request-Headers", "content-type")
        .body(String::new())
        .expect("Failed to build preflight request");

    let preflight_response = client
        .request(preflight_req)
        .await
        .expect("Failed to send preflight request");

    // Check preflight response headers
    assert!(
        preflight_response
            .headers()
            .contains_key("access-control-allow-origin"),
        "Preflight response should contain Access-Control-Allow-Origin header"
    );
    assert_eq!(
        preflight_response
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "*",
        "Preflight Access-Control-Allow-Origin should be '*'"
    );
    assert!(
        preflight_response
            .headers()
            .contains_key("access-control-allow-methods"),
        "Preflight response should contain Access-Control-Allow-Methods header"
    );
    assert!(
        preflight_response
            .headers()
            .contains_key("access-control-allow-headers"),
        "Preflight response should contain Access-Control-Allow-Headers header"
    );
}

#[tokio::test]
async fn test_rpc_cors_disabled_by_default() {
    use hyper::Request;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    // Create a node with RPC enabled but CORS disabled (default)
    let node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-cors-disabled-test".to_string()))
            .base_dir_prefix("test-fnn-node-cors-disabled-")
            .rpc_config(Some(gen_rpc_config()))
            .build(),
    )
    .await;

    // Get the RPC server address
    let rpc_addr = node
        .rpc_server
        .as_ref()
        .map(|(_, addr)| addr)
        .expect("RPC server should be running");

    let client = Client::builder(TokioExecutor::new()).build_http();

    // Test: Regular POST request should NOT have CORS headers when disabled
    let req = Request::builder()
        .method("POST")
        .uri(format!("http://{}", rpc_addr))
        .header("Content-Type", "application/json")
        .body(String::from(
            r#"{"jsonrpc":"2.0","method":"node_info","params":[],"id":1}"#,
        ))
        .expect("Failed to build request");

    let response = client.request(req).await.expect("Failed to send request");

    // CORS headers should NOT be present when CORS is disabled
    assert!(
        !response
            .headers()
            .contains_key("access-control-allow-origin"),
        "Response should NOT contain Access-Control-Allow-Origin header when CORS is disabled"
    );
}

/// Test that RPC status enums use consistent naming conventions (PascalCase).
/// This test verifies that ChannelState and other status enums in RPC responses
/// use PascalCase naming (e.g., "ChannelReady") rather than snake_case or SCREAMING_SNAKE_CASE.
#[test]
fn test_rpc_status_enum_naming_consistency() {
    use serde_json::Value;

    // Test ChannelState uses PascalCase
    let channel_state = ChannelState::ChannelReady;
    let json_str = serde_json::to_string(&channel_state).unwrap();
    let json_value: Value = serde_json::from_str(&json_str).unwrap();

    // Verify the state_name field uses PascalCase
    if let Some(state_name) = json_value.get("state_name").and_then(|v| v.as_str()) {
        assert!(
            !state_name.contains('_'),
            "ChannelState variant should use PascalCase without underscores, got: {}",
            state_name
        );
        assert_eq!(
            state_name, "ChannelReady",
            "ChannelState::ChannelReady should serialize to 'ChannelReady', got: {}",
            state_name
        );
    }

    // Verify no SCREAMING_SNAKE_CASE format
    assert!(
        !json_str.contains("CHANNEL_READY"),
        "ChannelState should NOT use SCREAMING_SNAKE_CASE format, got: {}",
        json_str
    );

    // Test all ChannelState variants use PascalCase
    use fiber_json_types::channel::{
        AwaitingChannelReadyFlags, AwaitingTxSignaturesFlags, CloseFlags,
        CollaboratingFundingTxFlags, NegotiatingFundingFlags, ShuttingDownFlags,
        SigningCommitmentFlags,
    };

    let states = vec![
        (
            ChannelState::NegotiatingFunding(NegotiatingFundingFlags(0)),
            "NegotiatingFunding",
            "",
        ),
        (
            ChannelState::CollaboratingFundingTx(CollaboratingFundingTxFlags(0)),
            "CollaboratingFundingTx",
            "",
        ),
        (
            ChannelState::SigningCommitment(SigningCommitmentFlags(0)),
            "SigningCommitment",
            "",
        ),
        (
            ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags(0)),
            "AwaitingTxSignatures",
            "",
        ),
        (
            ChannelState::AwaitingChannelReady(AwaitingChannelReadyFlags(0)),
            "AwaitingChannelReady",
            "",
        ),
        (ChannelState::ChannelReady, "ChannelReady", ""),
        (
            ChannelState::ShuttingDown(ShuttingDownFlags(0)),
            "ShuttingDown",
            "",
        ),
        (
            ChannelState::Closed(CloseFlags::COOPERATIVE.into()),
            "Closed",
            "COOPERATIVE",
        ),
    ];

    for (state, expected_name, expected_flags) in states {
        let json_str = serde_json::to_string(&state).unwrap();
        let json_value: Value = serde_json::from_str(&json_str).unwrap();

        if let Some(state_name) = json_value.get("state_name").and_then(|v| v.as_str()) {
            assert_eq!(
                state_name, expected_name,
                "ChannelState variant name mismatch: expected {}, got {}",
                expected_name, state_name
            );
            assert!(
                !state_name.contains('_'),
                "ChannelState variant should use PascalCase without underscores, got: {}",
                state_name
            );
        }

        // Verify state_flags format
        if let Some(state_flags) = json_value.get("state_flags").and_then(|v| v.as_str()) {
            if !expected_flags.is_empty() {
                assert_eq!(
                    state_flags, expected_flags,
                    "state_flags mismatch for {}: expected {}, got {}",
                    expected_name, expected_flags, state_flags
                );
            }
            // state_flags should be SCREAMING_SNAKE_CASE (not hex)
            assert!(
                !state_flags.starts_with("0x"),
                "state_flags should not be hex for {}, got: {}",
                expected_name,
                state_flags
            );
        }
    }

    // Test state_flags field format for state with multiple flags
    let state_with_flags = ChannelState::NegotiatingFunding(NegotiatingFundingFlags(
        NegotiatingFundingFlags::OUR_INIT_SENT | NegotiatingFundingFlags::THEIR_INIT_SENT,
    ));
    let json_str = serde_json::to_string(&state_with_flags).unwrap();
    let json_value: Value = serde_json::from_str(&json_str).unwrap();

    eprintln!("Serialized ChannelState with flags: {}", json_str);
    // Verify state_flags field exists and is SCREAMING_SNAKE_CASE
    if let Some(state_flags) = json_value.get("state_flags") {
        let flags_str = state_flags
            .as_str()
            .expect("state_flags should be a string");
        assert!(
            !flags_str.starts_with("0x"),
            "state_flags should be SCREAMING_SNAKE_CASE, not hex, got: {}",
            flags_str
        );
        // Should contain both flag names in SCREAMING_SNAKE_CASE
        assert!(
            flags_str.contains("OUR_INIT_SENT") || flags_str.contains("THEIR_INIT_SENT"),
            "state_flags should contain flag names in SCREAMING_SNAKE_CASE, got: {}",
            flags_str
        );
    } else {
        panic!("state_flags field not found in JSON: {}", json_str);
    }
}

#[tokio::test]
async fn test_rpc_connect_peer_empty_address() {
    let node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-0".to_string()))
            .base_dir_prefix("test-fnn-connect-empty-addr-")
            .rpc_config(Some(gen_rpc_config()))
            .build(),
    )
    .await;

    let res: Result<(), String> = node
        .send_rpc_request(
            "connect_peer",
            ConnectPeerParams {
                address: Some("".to_string()),
                pubkey: None,
                save: None,
                addr_type: None,
            },
        )
        .await;
    assert!(res.is_err());
    let err = res.unwrap_err();
    assert!(
        err.contains("address must not be empty"),
        "expected 'address must not be empty' error, got: {}",
        err
    );
}

#[tokio::test]
async fn test_rpc_connect_peer_no_address_no_pubkey() {
    let node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-0".to_string()))
            .base_dir_prefix("test-fnn-connect-no-params-")
            .rpc_config(Some(gen_rpc_config()))
            .build(),
    )
    .await;

    let res: Result<(), String> = node
        .send_rpc_request(
            "connect_peer",
            ConnectPeerParams {
                address: None,
                pubkey: None,
                save: None,
                addr_type: None,
            },
        )
        .await;
    assert!(res.is_err());
    let err = res.unwrap_err();
    assert!(
        err.contains("address") || err.contains("pubkey"),
        "expected error about missing address/pubkey, got: {}",
        err
    );
}

#[tokio::test]
async fn test_rpc_disconnect_peer_not_connected() {
    let node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node-0".to_string()))
            .base_dir_prefix("test-fnn-disconnect-not-connected-")
            .rpc_config(Some(gen_rpc_config()))
            .build(),
    )
    .await;

    // Use a valid-format but non-connected pubkey (compressed secp256k1 point)
    // This is a well-known generator point, so it's a valid curve point.
    let fake_pubkey = fiber_json_types::Pubkey::from_slice(&[
        0x02, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87,
        0x0b, 0x07, 0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16,
        0xf8, 0x17, 0x98,
    ])
    .unwrap();

    let res: Result<(), String> = node
        .send_rpc_request(
            "disconnect_peer",
            DisconnectPeerParams {
                pubkey: fake_pubkey,
            },
        )
        .await;
    assert!(res.is_err());
    let err = res.unwrap_err();
    assert!(
        err.contains("not connected"),
        "expected 'not connected' error, got: {}",
        err
    );
}

async fn list_channels_via_rpc(node: &NetworkNode, only_pending: Option<bool>) -> Vec<Channel> {
    let result: ListChannelsResult = node
        .send_rpc_request(
            "list_channels",
            ListChannelsParams {
                pubkey: None,
                include_closed: None,
                only_pending,
            },
        )
        .await
        .expect("list_channels");
    result.channels
}

fn find_listed_channel(channels: &[Channel], channel_id: JsonHash256) -> &Channel {
    channels
        .iter()
        .find(|channel| channel.channel_id == channel_id)
        .unwrap_or_else(|| panic!("channel {channel_id:?} not listed in {channels:#?}"))
}

async fn open_channel_via_rpc(
    node_a: &NetworkNode,
    node_b: &NetworkNode,
    commitment_delay_epoch: Option<EpochNumberWithFraction>,
) -> OpenChannelResult {
    node_a
        .send_rpc_request(
            "open_channel",
            OpenChannelParams {
                pubkey: node_b.pubkey.into(),
                funding_amount: MIN_RESERVED_CKB + 10000000000,
                public: Some(false),
                one_way: None,
                funding_udt_type_script: None,
                shutdown_script: None,
                commitment_delay_epoch: commitment_delay_epoch
                    .map(|epoch| epoch.full_value().into()),
                commitment_fee_rate: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_value_in_flight: None,
                max_tlc_number_in_flight: None,
            },
        )
        .await
        .expect("open_channel")
}

async fn expect_channel_pending_to_be_accepted(
    acceptor: &mut NetworkNode,
    initiator: &NetworkNode,
) {
    let initiator_pubkey = initiator.pubkey;
    acceptor
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _) if pubkey == &initiator_pubkey
            )
        })
        .await;
}

#[tokio::test]
async fn test_rpc_list_channels_reports_custom_commitment_delay_epoch() {
    // 1 1/2 epochs: a fractional value that differs from the default delay.
    let delay = EpochNumberWithFraction::new(1, 1, 2);
    let nodes = NetworkNode::new_interconnected_nodes(2, Some(gen_rpc_config())).await;
    let [node_a, mut node_b]: [NetworkNode; 2] = nodes.try_into().expect("2 nodes");

    let open = open_channel_via_rpc(&node_a, &node_b, Some(delay)).await;
    expect_channel_pending_to_be_accepted(&mut node_b, &node_a).await;
    let accept: AcceptChannelResult = node_b
        .send_rpc_request(
            "accept_channel",
            AcceptChannelParams {
                temporary_channel_id: open.temporary_channel_id,
                funding_amount: MIN_RESERVED_CKB,
                shutdown_script: None,
                max_tlc_value_in_flight: None,
                max_tlc_number_in_flight: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                tlc_expiry_delta: None,
            },
        )
        .await
        .expect("accept_channel");
    let channel_id = accept.channel_id;

    // Wait until both sides list the channel as ready.
    for node in [&node_a, &node_b] {
        let mut ready = false;
        for _ in 0..100 {
            let channels = list_channels_via_rpc(node, None).await;
            if channels
                .iter()
                .any(|c| c.channel_id == channel_id && c.state == ChannelState::ChannelReady)
            {
                ready = true;
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
        assert!(ready, "channel {channel_id:?} did not become ready");
    }

    for (node, is_acceptor) in [(&node_a, false), (&node_b, true)] {
        let channels = list_channels_via_rpc(node, None).await;
        let channel = find_listed_channel(&channels, channel_id);
        assert_eq!(channel.is_acceptor, is_acceptor);
        assert_eq!(
            channel.commitment_delay_epoch.map(|epoch| epoch.value()),
            Some(delay.full_value()),
            "unexpected commitment_delay_epoch on {} side",
            if is_acceptor { "acceptor" } else { "initiator" }
        );

        // On the wire the delay is the hex-encoded full u64 value.
        let raw = node
            .send_rpc_request_raw(
                "list_channels",
                ListChannelsParams {
                    pubkey: None,
                    include_closed: None,
                    only_pending: None,
                },
            )
            .await
            .expect("list_channels raw");
        let raw_channel = raw["channels"]
            .as_array()
            .expect("channels array")
            .iter()
            .find(|c| c["channel_id"] == serde_json::json!(channel_id))
            .expect("channel in raw response");
        assert_eq!(
            raw_channel["commitment_delay_epoch"],
            serde_json::json!(format!("{:#x}", delay.full_value()))
        );
    }
}

#[tokio::test]
async fn test_rpc_list_channels_reports_default_commitment_delay_epoch() {
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[(
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                node_b_funding_amount: MIN_RESERVED_CKB,
                ..Default::default()
            },
        )],
        2,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");
    let channel_id: JsonHash256 = channels[0].into();
    let default_delay = EpochNumberWithFraction::new(DEFAULT_COMMITMENT_DELAY_EPOCHS, 0, 1);

    for node in [&node_0, &node_1] {
        let channels = list_channels_via_rpc(node, None).await;
        let channel = find_listed_channel(&channels, channel_id);
        assert_eq!(channel.state, ChannelState::ChannelReady);
        assert_eq!(
            channel.commitment_delay_epoch.map(|epoch| epoch.value()),
            Some(default_delay.full_value())
        );
    }
}

#[tokio::test]
async fn test_rpc_list_pending_channels_reports_initiator_commitment_delay_epoch() {
    let delay = EpochNumberWithFraction::new(1, 1, 2);
    let nodes = NetworkNode::new_interconnected_nodes(2, Some(gen_rpc_config())).await;
    let [node_a, mut node_b]: [NetworkNode; 2] = nodes.try_into().expect("2 nodes");

    let open = open_channel_via_rpc(&node_a, &node_b, Some(delay)).await;
    expect_channel_pending_to_be_accepted(&mut node_b, &node_a).await;
    let temp_channel_id = open.temporary_channel_id;

    // The acceptor has not called accept_channel yet, so it holds no channel state: the entry
    // comes from the inbound request (OpenChannelV2) waiting for acceptance.
    assert!(node_b
        .get_channel_actor_state_unchecked(temp_channel_id.into())
        .is_none());
    let channels = list_channels_via_rpc(&node_b, Some(true)).await;
    let channel = find_listed_channel(&channels, temp_channel_id);
    assert!(channel.is_acceptor);
    assert_eq!(channel.pubkey, node_a.pubkey.into());
    assert!(matches!(channel.state, ChannelState::NegotiatingFunding(_)));
    assert_eq!(
        channel.commitment_delay_epoch.map(|epoch| epoch.value()),
        Some(delay.full_value())
    );

    // The initiator already stored its channel state and reports the same delay.
    let channels = list_channels_via_rpc(&node_a, Some(true)).await;
    let channel = find_listed_channel(&channels, temp_channel_id);
    assert!(!channel.is_acceptor);
    assert_eq!(
        channel.commitment_delay_epoch.map(|epoch| epoch.value()),
        Some(delay.full_value())
    );
}

#[tokio::test]
async fn test_rpc_list_pending_channels_without_channel_state_has_no_commitment_delay_epoch() {
    let delay = EpochNumberWithFraction::new(1, 1, 2);
    let nodes = NetworkNode::new_interconnected_nodes(2, Some(gen_rpc_config())).await;
    let [mut node_a, mut node_b]: [NetworkNode; 2] = nodes.try_into().expect("2 nodes");

    let open = open_channel_via_rpc(&node_a, &node_b, Some(delay)).await;
    expect_channel_pending_to_be_accepted(&mut node_b, &node_a).await;
    let temp_channel_id = open.temporary_channel_id;

    // Abandoning the unaccepted outbound channel deletes its channel state and leaves only the
    // (failed) opening record.
    let _: () = node_a
        .send_rpc_request(
            "abandon_channel",
            AbandonChannelParams {
                channel_id: temp_channel_id,
            },
        )
        .await
        .expect("abandon_channel");
    let abandoned_id: Hash256 = temp_channel_id.into();
    node_a
        .expect_event(
            |event| matches!(event, NetworkServiceEvent::ChannelAbandon(id) if id == &abandoned_id),
        )
        .await;
    assert!(node_a
        .get_channel_actor_state_unchecked(abandoned_id)
        .is_none());

    let channels = list_channels_via_rpc(&node_a, Some(true)).await;
    let channel = find_listed_channel(&channels, temp_channel_id);
    assert!(!channel.is_acceptor);
    assert!(matches!(
        channel.state,
        ChannelState::Closed(flags) if flags.0 == CloseFlags::FUNDING_ABORTED.bits()
    ));
    assert_eq!(channel.commitment_delay_epoch, None);

    let raw = node_a
        .send_rpc_request_raw(
            "list_channels",
            ListChannelsParams {
                pubkey: None,
                include_closed: None,
                only_pending: Some(true),
            },
        )
        .await
        .expect("list_channels raw");
    let raw_channel = raw["channels"]
        .as_array()
        .expect("channels array")
        .iter()
        .find(|c| c["channel_id"] == serde_json::json!(temp_channel_id))
        .expect("channel in raw response");
    assert_eq!(
        raw_channel["commitment_delay_epoch"],
        serde_json::Value::Null
    );
}
