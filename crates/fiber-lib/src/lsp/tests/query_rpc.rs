//! Cross-tenant coverage for invoice and payment query RPCs.

use std::str::FromStr;

use biscuit_auth::{macros::biscuit, KeyPair, PrivateKey};
use jsonrpsee::{
    core::client::ClientT,
    http_client::{HttpClient, HttpClientBuilder},
    rpc_params,
};

use super::integration::{authenticated_client, create_lsp_test_network_inner};
use crate::{
    fiber::{
        graph::NetworkGraphStateStore,
        payment::{PaymentSession, SendPaymentData},
    },
    fiber_types::{Hash256, PaymentStatus, Pubkey},
    invoice::{CkbInvoice, Currency, InvoiceBuilder, InvoiceStore},
    rpc::{
        invoice::{GetInvoiceParams, GetInvoiceResult, ListInvoicesParams, ListInvoicesResult},
        payment::{GetPaymentCommandParams, GetPaymentCommandResult},
        server::start_rpc,
    },
    tests::{gen_rpc_config, get_test_root_actor, init_tracing, HUGE_CKB_AMOUNT},
};

fn invoice(payment_hash: Hash256) -> CkbInvoice {
    InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000))
        .payment_hash(payment_hash)
        .build()
        .expect("build test invoice")
}

fn payment_session(payment_hash: Hash256, target_pubkey: Pubkey) -> PaymentSession {
    PaymentSession {
        request: SendPaymentData {
            upstream_tlc_key: None,
            target_pubkey,
            amount: 1_000,
            payment_hash,
            invoice: None,
            final_tlc_expiry_delta: 0,
            tlc_expiry_limit: 0,
            timeout: None,
            max_fee_amount: None,
            max_parts: None,
            keysend: false,
            udt_type_script: None,
            preimage: None,
            custom_records: None,
            allow_self_payment: false,
            hop_hints: Vec::new(),
            router: Vec::new(),
            allow_mpp: false,
            dry_run: false,
            trampoline_hops: None,
            trampoline_context: None,
        },
        last_error: None,
        last_error_code: None,
        try_limit: 3,
        status: PaymentStatus::Created,
        created_at: 1,
        last_updated_at: 1,
        cached_attempts: Vec::new(),
    }
}

fn invoice_params(payment_hash: Hash256, tenant_id: Option<&str>) -> GetInvoiceParams {
    GetInvoiceParams {
        payment_hash: payment_hash.into(),
        tenant_id: tenant_id.map(str::to_string),
    }
}

fn payment_params(payment_hash: Hash256, tenant_id: Option<&str>) -> GetPaymentCommandParams {
    GetPaymentCommandParams {
        payment_hash: payment_hash.into(),
        tenant_id: tenant_id.map(str::to_string),
    }
}

#[tokio::test]
async fn query_rpcs_resolve_tenant_scope_and_operator_lsp_permission() {
    init_tracing();

    let network = create_lsp_test_network_inner(
        &[],
        2,
        &[
            ((0, "u1"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((0, "u2"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        false,
    )
    .await;
    let lsp = network.lsp(0);
    let tenant_a = network.tenant(0, "u1");
    let tenant_b = network.tenant(0, "u2");
    let public_node = &network.nodes[0];

    let tenant_a_invoice_hash = Hash256::from([0xA1; 32]);
    let tenant_b_invoice_hash = Hash256::from([0xB1; 32]);
    let public_invoice_hash = Hash256::from([0xC1; 32]);
    tenant_a
        .node
        .store
        .insert_invoice(invoice(tenant_a_invoice_hash), None)
        .expect("insert tenant A invoice");
    tenant_b
        .node
        .store
        .insert_invoice(invoice(tenant_b_invoice_hash), None)
        .expect("insert tenant B invoice");
    public_node
        .store
        .insert_invoice(invoice(public_invoice_hash), None)
        .expect("insert public invoice");

    let tenant_a_payment_hash = Hash256::from([0xA2; 32]);
    let tenant_b_payment_hash = Hash256::from([0xB2; 32]);
    let public_payment_hash = Hash256::from([0xC2; 32]);
    tenant_a
        .node
        .store
        .insert_payment_session(payment_session(tenant_a_payment_hash, tenant_a.node.pubkey));
    tenant_b
        .node
        .store
        .insert_payment_session(payment_session(tenant_b_payment_hash, tenant_b.node.pubkey));
    public_node
        .store
        .insert_payment_session(payment_session(public_payment_hash, public_node.pubkey));

    let private_key =
        PrivateKey::from_str(&lsp.biscuit_private_key).expect("parse test Biscuit key");
    let biscuit_root = KeyPair::from(&private_key);
    let query_token = biscuit!(r#"read("invoices"); read("payments");"#)
        .build(&biscuit_root)
        .expect("build query operator token")
        .to_base64()
        .expect("encode query operator token");
    let lsp_query_token = biscuit!(r#"read("invoices"); read("payments"); read("lsp");"#)
        .build(&biscuit_root)
        .expect("build LSP query operator token")
        .to_base64()
        .expect("encode LSP query operator token");
    let query_client = authenticated_client(lsp.rpc_addr, &query_token);
    let lsp_query_client = authenticated_client(lsp.rpc_addr, &lsp_query_token);

    // Listing needs no known hash. Prove that the entire page, not just a
    // single lookup, is confined to the selected namespace.
    let list = async |client: &HttpClient, tenant_id: Option<&str>| {
        client
            .request::<ListInvoicesResult, _>(
                "list_invoices",
                rpc_params![ListInvoicesParams {
                    tenant_id: tenant_id.map(str::to_owned),
                    ..Default::default()
                }],
            )
            .await
    };
    let a = Some(tenant_a.tenant_id.as_str());
    let b = Some(tenant_b.tenant_id.as_str());
    for (client, target, expected) in [
        (&tenant_a.client, None, tenant_a_invoice_hash),
        (&tenant_a.client, a, tenant_a_invoice_hash),
        (&tenant_b.client, None, tenant_b_invoice_hash),
        (&query_client, None, public_invoice_hash),
        (&lsp_query_client, b, tenant_b_invoice_hash),
    ] {
        let page = list(client, target).await.unwrap();
        assert_eq!(page.invoices.len(), 1);
        assert_eq!(page.invoices[0].invoice.data.payment_hash, expected.into());
        assert_eq!(page.last_cursor, None);
    }
    for (client, target, expected) in [
        (&tenant_a.client, b, "another tenant"),
        (&query_client, a, "explicit tenant_id requires"),
        (&lsp.client, a, "Unauthorized"), // read("lsp") without read("invoices")
        (&lsp_query_client, Some("missing"), "not registered"),
    ] {
        let err = list(client, target)
            .await
            .err()
            .expect("must deny invoice listing");
        assert!(err.to_string().contains(expected), "{err}");
    }

    // `list_payments` enforces the exact same namespace scoping and tenant_id authorization.
    let list_payments = async |client: &HttpClient, tenant_id: Option<&str>| {
        client
            .request::<fiber_json_types::ListPaymentsResult, _>(
                "list_payments",
                rpc_params![fiber_json_types::ListPaymentsParams {
                    tenant_id: tenant_id.map(str::to_owned),
                    ..Default::default()
                }],
            )
            .await
    };
    for (client, target, expected) in [
        (&tenant_a.client, None, tenant_a_payment_hash),
        (&tenant_a.client, a, tenant_a_payment_hash),
        (&tenant_b.client, None, tenant_b_payment_hash),
        (&query_client, None, public_payment_hash),
        (&lsp_query_client, b, tenant_b_payment_hash),
    ] {
        let page = list_payments(client, target).await.unwrap();
        assert_eq!(page.payments.len(), 1);
        assert_eq!(page.payments[0].payment_hash, expected.into());
        assert_eq!(page.last_cursor, None);
    }
    for (client, target, expected) in [
        (&tenant_a.client, b, "another tenant"),
        (&query_client, a, "explicit tenant_id requires"),
        (&lsp.client, a, "Unauthorized"), // read("lsp") without read("payments")
        (&lsp_query_client, Some("missing"), "not registered"),
    ] {
        let err = list_payments(client, target)
            .await
            .expect_err("must deny payment listing");
        assert!(err.to_string().contains(expected), "{err}");
    }

    // Tenant tokens default to their own namespace and may repeat their own id.
    for tenant_id in [None, Some(tenant_a.tenant_id.as_str())] {
        let invoice: GetInvoiceResult = tenant_a
            .client
            .request(
                "get_invoice",
                rpc_params![invoice_params(tenant_a_invoice_hash, tenant_id)],
            )
            .await
            .expect("tenant A reads its invoice");
        assert_eq!(
            invoice.invoice.data.payment_hash,
            tenant_a_invoice_hash.into()
        );

        let payment: GetPaymentCommandResult = tenant_a
            .client
            .request(
                "get_payment",
                rpc_params![payment_params(tenant_a_payment_hash, tenant_id)],
            )
            .await
            .expect("tenant A reads its payment");
        assert_eq!(payment.payment_hash, tenant_a_payment_hash.into());
    }

    // Cross-tenant selection is always denied for a tenant token.
    let invoice_error = tenant_a
        .client
        .request::<GetInvoiceResult, _>(
            "get_invoice",
            rpc_params![invoice_params(
                tenant_b_invoice_hash,
                Some(tenant_b.tenant_id.as_str())
            )],
        )
        .await
        .err()
        .expect("tenant A must not query tenant B's invoice");
    assert!(
        invoice_error.to_string().contains("another tenant"),
        "{invoice_error}"
    );
    let payment_error = tenant_b
        .client
        .request::<GetPaymentCommandResult, _>(
            "get_payment",
            rpc_params![payment_params(
                tenant_a_payment_hash,
                Some(tenant_a.tenant_id.as_str())
            )],
        )
        .await
        .expect_err("tenant B must not query tenant A's payment");
    assert!(
        payment_error.to_string().contains("another tenant"),
        "{payment_error}"
    );

    // Operator targeting a tenant needs the normal query capability plus read("lsp").
    let invoice_error = query_client
        .request::<GetInvoiceResult, _>(
            "get_invoice",
            rpc_params![invoice_params(
                tenant_a_invoice_hash,
                Some(tenant_a.tenant_id.as_str())
            )],
        )
        .await
        .err()
        .expect("invoice query without read(\"lsp\") must fail");
    assert!(
        matches!(&invoice_error, jsonrpsee::core::ClientError::Call(error)
            if error.message().contains("read(\"lsp\")")),
        "{invoice_error}"
    );
    let payment_error = query_client
        .request::<GetPaymentCommandResult, _>(
            "get_payment",
            rpc_params![payment_params(
                tenant_a_payment_hash,
                Some(tenant_a.tenant_id.as_str())
            )],
        )
        .await
        .expect_err("payment query without read(\"lsp\") must fail");
    assert!(
        matches!(&payment_error, jsonrpsee::core::ClientError::Call(error)
            if error.message().contains("read(\"lsp\")")),
        "{payment_error}"
    );

    // With both capabilities the operator can select either hosted tenant.
    for (tenant, invoice_hash, payment_hash) in [
        (tenant_a, tenant_a_invoice_hash, tenant_a_payment_hash),
        (tenant_b, tenant_b_invoice_hash, tenant_b_payment_hash),
    ] {
        let invoice: GetInvoiceResult = lsp_query_client
            .request(
                "get_invoice",
                rpc_params![invoice_params(
                    invoice_hash,
                    Some(tenant.tenant_id.as_str())
                )],
            )
            .await
            .expect("operator reads selected tenant invoice");
        assert_eq!(invoice.invoice.data.payment_hash, invoice_hash.into());

        let payment: GetPaymentCommandResult = lsp_query_client
            .request(
                "get_payment",
                rpc_params![payment_params(
                    payment_hash,
                    Some(tenant.tenant_id.as_str())
                )],
            )
            .await
            .expect("operator reads selected tenant payment");
        assert_eq!(payment.payment_hash, payment_hash.into());
    }

    // Original clients send only payment_hash; a missing tenant_id keeps the public namespace.
    let public_invoice: GetInvoiceResult = query_client
        .request(
            "get_invoice",
            rpc_params![serde_json::json!({
                "payment_hash": fiber_json_types::Hash256::from(public_invoice_hash),
            })],
        )
        .await
        .expect("operator reads public invoice");
    assert_eq!(
        public_invoice.invoice.data.payment_hash,
        public_invoice_hash.into()
    );
    let public_payment: GetPaymentCommandResult = query_client
        .request(
            "get_payment",
            rpc_params![serde_json::json!({
                "payment_hash": fiber_json_types::Hash256::from(public_payment_hash),
            })],
        )
        .await
        .expect("operator reads public payment");
    assert_eq!(public_payment.payment_hash, public_payment_hash.into());

    // An unknown or unavailable target is an error, never a public fallback.
    let missing_error = lsp_query_client
        .request::<GetInvoiceResult, _>(
            "get_invoice",
            rpc_params![invoice_params(tenant_a_invoice_hash, Some("missing"))],
        )
        .await
        .err()
        .expect("unknown tenant must fail");
    assert!(
        missing_error.to_string().contains("not registered"),
        "{missing_error}"
    );

    // Auth-disabled local RPC may explicitly select a tenant.
    let mut local_config = gen_rpc_config();
    local_config.enabled_modules = vec!["invoice".to_string(), "payment".to_string()];
    let root_actor = get_test_root_actor().await;
    let crate::rpc::server::RpcServer {
        handle: local_handle,
        http_address: local_addr,
        ..
    } = start_rpc(
        local_config,
        None,
        Some(public_node.fiber_config.clone()),
        Some(public_node.network_actor.clone()),
        None,
        Some(lsp.actor.clone()),
        public_node.store.clone(),
        None,
        None,
        root_actor.get_cell(),
        None,
        public_node.signing_events.clone(),
        #[cfg(debug_assertions)]
        None,
        #[cfg(debug_assertions)]
        None,
    )
    .await
    .expect("start auth-disabled local RPC");
    let local_client = HttpClientBuilder::default()
        .build(format!("http://{local_addr}"))
        .expect("build local RPC client");
    let local_invoice: GetInvoiceResult = local_client
        .request(
            "get_invoice",
            rpc_params![invoice_params(
                tenant_a_invoice_hash,
                Some(tenant_a.tenant_id.as_str())
            )],
        )
        .await
        .expect("local RPC selects tenant invoice");
    assert_eq!(
        local_invoice.invoice.data.payment_hash,
        tenant_a_invoice_hash.into()
    );
    let local_payment: GetPaymentCommandResult = local_client
        .request(
            "get_payment",
            rpc_params![payment_params(
                tenant_a_payment_hash,
                Some(tenant_a.tenant_id.as_str())
            )],
        )
        .await
        .expect("local RPC selects tenant payment");
    assert_eq!(local_payment.payment_hash, tenant_a_payment_hash.into());

    local_handle.stop().expect("stop local RPC server");
    local_handle.stopped().await;
    network.stop().await;
}

#[tokio::test]
async fn cold_tenant_store_queries_do_not_activate_or_evict_tenants() {
    use crate::rpc::lsp::{
        ListLspTenantsResult, LspServiceStatus, LspTenantParams, LspTenantRuntimeStatus,
        LspTenantStatus,
    };
    use fiber_json_types::{ListPaymentsParams, ListPaymentsResult};

    init_tracing();

    let network = create_lsp_test_network_inner(
        &[],
        2,
        &[
            ((0, "u1"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((0, "u2"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        false,
    )
    .await;
    let lsp = network.lsp(0);
    let tenant_a = network.tenant(0, "u1");
    let tenant_b = network.tenant(0, "u2");

    let tenant_b_invoice_hash = Hash256::from([0xD1; 32]);
    let tenant_b_payment_hash = Hash256::from([0xD2; 32]);
    tenant_b
        .node
        .store
        .insert_invoice(invoice(tenant_b_invoice_hash), None)
        .expect("insert tenant B invoice");
    tenant_b
        .node
        .store
        .insert_payment_session(payment_session(tenant_b_payment_hash, tenant_b.node.pubkey));

    // Evict tenant B so it is cold while tenant A remains active.
    let evicted: LspTenantStatus = lsp
        .client
        .request(
            "lsp_evict_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant_b.tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("evict tenant B to cold");
    assert!(matches!(
        evicted.runtime_status,
        LspTenantRuntimeStatus::Cold
    ));

    let status_before: LspServiceStatus = lsp
        .client
        .request("lsp_get_status", rpc_params![])
        .await
        .expect("status before queries");
    assert_eq!(status_before.active_tenants, 1);

    let private_key =
        PrivateKey::from_str(&lsp.biscuit_private_key).expect("parse test Biscuit key");
    let biscuit_root = KeyPair::from(&private_key);
    let readonly_lsp_token = biscuit!(r#"read("invoices"); read("payments"); read("lsp");"#)
        .build(&biscuit_root)
        .expect("build read-only lsp query token")
        .to_base64()
        .expect("encode read-only lsp query token");
    let readonly_client = authenticated_client(lsp.rpc_addr, &readonly_lsp_token);

    // Invalid params (limit = 0) are rejected before touching tenant state.
    let err = readonly_client
        .request::<ListInvoicesResult, _>(
            "list_invoices",
            rpc_params![ListInvoicesParams {
                tenant_id: Some(tenant_b.tenant_id.as_str().to_string()),
                limit: Some(0),
                ..Default::default()
            }],
        )
        .await
        .err()
        .expect("limit=0 must fail for list_invoices");
    assert!(err.to_string().contains("limit must be positive"), "{err}");

    let err = readonly_client
        .request::<ListPaymentsResult, _>(
            "list_payments",
            rpc_params![ListPaymentsParams {
                tenant_id: Some(tenant_b.tenant_id.as_str().to_string()),
                limit: Some(0),
                ..Default::default()
            }],
        )
        .await
        .expect_err("limit=0 must fail for list_payments");
    assert!(err.to_string().contains("limit must be positive"), "{err}");

    // Valid store-only queries against cold tenant B succeed without activating tenant B.
    let inv_page: ListInvoicesResult = readonly_client
        .request(
            "list_invoices",
            rpc_params![ListInvoicesParams {
                tenant_id: Some(tenant_b.tenant_id.as_str().to_string()),
                ..Default::default()
            }],
        )
        .await
        .expect("list_invoices on cold tenant B");
    assert_eq!(inv_page.invoices.len(), 1);
    assert_eq!(
        inv_page.invoices[0].invoice.data.payment_hash,
        tenant_b_invoice_hash.into()
    );

    let pay_page: ListPaymentsResult = readonly_client
        .request(
            "list_payments",
            rpc_params![ListPaymentsParams {
                tenant_id: Some(tenant_b.tenant_id.as_str().to_string()),
                ..Default::default()
            }],
        )
        .await
        .expect("list_payments on cold tenant B");
    assert_eq!(pay_page.payments.len(), 1);
    assert_eq!(
        pay_page.payments[0].payment_hash,
        tenant_b_payment_hash.into()
    );

    let inv: GetInvoiceResult = readonly_client
        .request(
            "get_invoice",
            rpc_params![invoice_params(
                tenant_b_invoice_hash,
                Some(tenant_b.tenant_id.as_str())
            )],
        )
        .await
        .expect("get_invoice on cold tenant B");
    assert_eq!(inv.invoice.data.payment_hash, tenant_b_invoice_hash.into());

    // Tenant B must still be cold and tenant A must still be active.
    let status_after: LspServiceStatus = lsp
        .client
        .request("lsp_get_status", rpc_params![])
        .await
        .expect("status after queries");
    assert_eq!(status_after.active_tenants, 1);

    let listed: ListLspTenantsResult = lsp
        .client
        .request("lsp_list_tenants", rpc_params![])
        .await
        .expect("list tenants");
    let status_a = listed
        .tenants
        .iter()
        .find(|t| t.tenant_id == tenant_a.tenant_id.as_str())
        .expect("tenant A listed");
    let status_b = listed
        .tenants
        .iter()
        .find(|t| t.tenant_id == tenant_b.tenant_id.as_str())
        .expect("tenant B listed");
    assert!(matches!(
        status_a.runtime_status,
        LspTenantRuntimeStatus::Active
    ));
    assert!(matches!(
        status_b.runtime_status,
        LspTenantRuntimeStatus::Cold
    ));

    network.stop().await;
}

#[tokio::test]
async fn active_tenant_store_queries_skip_migration_scan_during_concurrent_channel_writes() {
    use crate::fiber::channel::{ChannelActorState, ChannelActorStateStore};
    use crate::store::sample::StoreSample;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    init_tracing();

    let network = create_lsp_test_network_inner(
        &[],
        2,
        &[((0, "u1"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))],
        false,
    )
    .await;
    let lsp = network.lsp(0);
    let tenant_a = network.tenant(0, "u1");
    let inv_hash = Hash256::from([0xE1; 32]);
    tenant_a
        .node
        .store
        .insert_invoice(invoice(inv_hash), None)
        .expect("insert tenant A invoice");

    let template = ChannelActorState::samples(1)
        .into_iter()
        .next()
        .expect("valid sample channel state");

    // Seed several synthetic channels and churn their IDs concurrently via
    // `move_channel_actor_state` while `GetTenantStore` / `list_invoices` run.
    let writer_store = tenant_a.node.store.clone();
    let mut churn_states: Vec<_> = (0..12)
        .map(|_| {
            let mut state = template.clone();
            state.core.id = crate::gen_rand_sha256_hash();
            writer_store.move_channel_actor_state(&state.id.clone(), state.clone());
            state
        })
        .collect();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_writer = Arc::clone(&stop);
    let writer = std::thread::spawn(move || {
        let mut idx = 0usize;
        while !stop_writer.load(Ordering::Relaxed) {
            let slot = idx % churn_states.len();
            let old_id = churn_states[slot].id;
            churn_states[slot].core.id = crate::gen_rand_sha256_hash();
            writer_store.move_channel_actor_state(&old_id, churn_states[slot].clone());
            idx += 1;
        }
    });

    for _ in 0..80 {
        let store = ractor::call!(
            lsp.actor,
            crate::lsp::LspServiceMessage::GetTenantStore,
            tenant_a.tenant_id.clone()
        )
        .expect("LspService alive")
        .expect("active tenant GetTenantStore must not race with channel writes");
        assert!(store.get_invoice(&inv_hash).is_some());
    }

    for _ in 0..20 {
        let page: ListInvoicesResult = tenant_a
            .client
            .request("list_invoices", rpc_params![ListInvoicesParams::default()])
            .await
            .expect("list_invoices on active tenant must succeed under concurrent channel churn");
        assert_eq!(page.invoices.len(), 1);
        assert_eq!(page.invoices[0].invoice.data.payment_hash, inv_hash.into());
    }

    stop.store(true, Ordering::Relaxed);
    writer.join().expect("channel writer thread exits cleanly");
    network.stop().await;
}

#[tokio::test]
async fn cold_pre_migration_tenant_queries_backfill_indexes_without_activating() {
    use crate::rpc::lsp::{
        ListLspTenantsResult, LspServiceStatus, LspTenantParams, LspTenantRuntimeStatus,
        LspTenantStatus,
    };
    use fiber_json_types::{ListPaymentsParams, ListPaymentsResult};
    use fiber_store::{
        migration::{LATEST_DB_VERSION, MIGRATION_VERSION_KEY},
        StorageBackend,
    };
    use fiber_types::schema::{
        INVOICE_CREATED_AT_INDEX_PREFIX, PAYMENT_SESSION_CREATED_AT_INDEX_PREFIX,
    };

    init_tracing();

    let network = create_lsp_test_network_inner(
        &[],
        2,
        &[
            ((0, "u1"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((0, "u2"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        false,
    )
    .await;
    let lsp = network.lsp(0);
    let tenant_b = network.tenant(0, "u2");

    let inv_hash = Hash256::from([0xE2; 32]);
    let pay_hash = Hash256::from([0xE3; 32]);
    tenant_b
        .node
        .store
        .insert_invoice(invoice(inv_hash), None)
        .expect("insert tenant B invoice");
    tenant_b
        .node
        .store
        .insert_payment_session(payment_session(pay_hash, tenant_b.node.pubkey));

    // Evict tenant B so it is cold, then rewind its namespace to a pre-index schema version.
    let evicted: LspTenantStatus = lsp
        .client
        .request(
            "lsp_evict_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant_b.tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("evict tenant B");
    assert!(matches!(
        evicted.runtime_status,
        LspTenantRuntimeStatus::Cold
    ));

    for prefix in [
        INVOICE_CREATED_AT_INDEX_PREFIX,
        PAYMENT_SESSION_CREATED_AT_INDEX_PREFIX,
    ] {
        for (key, _) in tenant_b.node.store.prefix_iterator(vec![prefix]) {
            tenant_b.node.store.delete(key);
        }
    }
    tenant_b
        .node
        .store
        .put(MIGRATION_VERSION_KEY, b"20261202000001");
    assert!(!tenant_b.node.store.is_current_schema());

    let private_key =
        PrivateKey::from_str(&lsp.biscuit_private_key).expect("parse test Biscuit key");
    let biscuit_root = KeyPair::from(&private_key);
    let readonly_lsp_token = biscuit!(r#"read("invoices"); read("payments"); read("lsp");"#)
        .build(&biscuit_root)
        .expect("build read-only lsp query token")
        .to_base64()
        .expect("encode read-only lsp query token");
    let readonly_client = authenticated_client(lsp.rpc_addr, &readonly_lsp_token);

    // Cold read queries must migrate/backfill time indexes and return data without activating.
    let inv_page: ListInvoicesResult = readonly_client
        .request(
            "list_invoices",
            rpc_params![ListInvoicesParams {
                tenant_id: Some(tenant_b.tenant_id.as_str().to_string()),
                ..Default::default()
            }],
        )
        .await
        .expect("list_invoices backfills cold pre-migration tenant");
    assert_eq!(inv_page.invoices.len(), 1);
    assert_eq!(
        inv_page.invoices[0].invoice.data.payment_hash,
        inv_hash.into()
    );

    let pay_page: ListPaymentsResult = readonly_client
        .request(
            "list_payments",
            rpc_params![ListPaymentsParams {
                tenant_id: Some(tenant_b.tenant_id.as_str().to_string()),
                ..Default::default()
            }],
        )
        .await
        .expect("list_payments backfills cold pre-migration tenant");
    assert_eq!(pay_page.payments.len(), 1);
    assert_eq!(pay_page.payments[0].payment_hash, pay_hash.into());

    assert_eq!(
        tenant_b.node.store.get(MIGRATION_VERSION_KEY).as_deref(),
        Some(LATEST_DB_VERSION.as_bytes())
    );

    let status_after: LspServiceStatus = lsp
        .client
        .request("lsp_get_status", rpc_params![])
        .await
        .expect("status after cold backfill");
    assert_eq!(status_after.active_tenants, 1);

    let listed: ListLspTenantsResult = lsp
        .client
        .request("lsp_list_tenants", rpc_params![])
        .await
        .expect("list tenants");
    let status_b = listed
        .tenants
        .iter()
        .find(|t| t.tenant_id == tenant_b.tenant_id.as_str())
        .expect("tenant B listed");
    assert!(matches!(
        status_b.runtime_status,
        LspTenantRuntimeStatus::Cold
    ));

    network.stop().await;
}
