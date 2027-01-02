use super::*;

#[test]
fn test_auth_reject_error_reports_run_limit_reason() {
    let cases = [
        (
            RunLimit::Timeout,
            "Unauthorized: Biscuit authorization timed out",
        ),
        (
            RunLimit::TooManyFacts,
            "Unauthorized: Biscuit authorization generated too many facts",
        ),
        (
            RunLimit::TooManyIterations,
            "Unauthorized: Biscuit authorization exceeded the iteration limit",
        ),
        (
            RunLimit::UnexpectedQueryResult(1, 2),
            "Unauthorized: Biscuit authorization returned unexpected query results",
        ),
    ];

    for (limit, message) in cases {
        let error = Error::new(BiscuitError::RunLimit(limit));
        let rpc_error = auth_reject_error("test_method", &error);

        assert_eq!(rpc_error.code(), -32999);
        assert_eq!(rpc_error.message(), message);
    }
}

#[test]
fn test_auth_reject_error_keeps_generic_unauthorized_message() {
    let error = anyhow!("missing token");
    let rpc_error = auth_reject_error("test_method", &error);

    assert_eq!(rpc_error.code(), -32999);
    assert_eq!(rpc_error.message(), "Unauthorized");
}

type RecordedCalls = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

#[derive(Clone, Default)]
struct RecordingRpcService {
    calls: RecordedCalls,
    batch_errors: Arc<std::sync::Mutex<Vec<i32>>>,
    notifications: Arc<std::sync::Mutex<Vec<String>>>,
}

impl RpcServiceT for RecordingRpcService {
    type MethodResponse = MethodResponse;
    type BatchResponse = MethodResponse;
    type NotificationResponse = MethodResponse;

    fn call<'a>(&self, req: Request<'a>) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
        let calls = self.calls.clone();
        let method = req.method_name().to_owned();
        let params = req.params.as_ref().map(|p| p.get().to_owned());
        async move {
            calls.lock().unwrap().push((method, params));
            MethodResponse::notification()
        }
    }

    fn batch<'a>(&self, batch: Batch<'a>) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        let calls = self.calls.clone();
        let batch_errors = self.batch_errors.clone();
        let notifications = self.notifications.clone();
        async move {
            for entry in batch.into_iter() {
                match entry {
                    Ok(BatchEntry::Call(req)) => {
                        calls.lock().unwrap().push((
                            req.method_name().to_owned(),
                            req.params.as_ref().map(|p| p.get().to_owned()),
                        ));
                    }
                    Ok(BatchEntry::Notification(n)) => {
                        notifications
                            .lock()
                            .unwrap()
                            .push(n.method_name().to_owned());
                    }
                    Err(err) => {
                        let (err_obj, _) = err.into_parts();
                        batch_errors.lock().unwrap().push(err_obj.code());
                    }
                }
            }
            MethodResponse::notification()
        }
    }

    fn notification<'a>(
        &self,
        n: Notification<'a>,
    ) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
        let notifications = self.notifications.clone();
        async move {
            notifications
                .lock()
                .unwrap()
                .push(n.method_name().to_owned());
            MethodResponse::notification()
        }
    }
}

#[tokio::test]
async fn test_auth_notify_rejects_context_scoped_watchtower_notifications() {
    use biscuit_auth::KeyPair;

    let root = KeyPair::new();
    let token = biscuit_auth::Biscuit::builder()
        .code(
            r#"
            role("tenant");
            tenant("tenant-a");
            node("111111");
            read("watchtower");
            write("watchtower");
            "#,
        )
        .unwrap()
        .build(&root)
        .unwrap()
        .to_base64()
        .unwrap();

    let auth = Arc::new(
        BiscuitAuth::from_pubkey(root.public().to_string())
            .unwrap()
            .with_lsp_enabled(true),
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );

    // 1. Authenticated tenant mode: standalone and batch notifications for watchtower methods
    //    must never reach inner service.
    let inner = RecordingRpcService::default();
    let mw = BiscuitAuthMiddleware {
        headers,
        inner: inner.clone(),
        auth: auth.clone(),
        enable_auth: true,
    };
    let params = serde_json::value::to_raw_value(&serde_json::json!([
        {"node_id": "", "tenant_scoped": false},
        {"payment_hash": "0x0000000000000000000000000000000000000000000000000000000000000000"}
    ]))
    .unwrap();
    let resp = mw
        .notification(Notification::new(
            Cow::Borrowed("remove_preimage"),
            Some(Cow::Owned(params.clone())),
        ))
        .await;
    assert!(
        resp.is_notification(),
        "rejected watchtower notification must remain silent per JSON-RPC 2.0"
    );
    assert!(
        inner.notifications.lock().unwrap().is_empty(),
        "inner service must never receive watchtower notification"
    );

    let batch = Batch::from(vec![Ok(BatchEntry::Notification(Notification::new(
        Cow::Borrowed("create_watch_channel"),
        Some(Cow::Owned(params.clone())),
    )))]);
    let batch_resp = mw.batch(batch).await;
    assert!(
        batch_resp.is_notification(),
        "batch of only rejected notifications must remain silent without Invalid request"
    );
    assert!(
        inner.notifications.lock().unwrap().is_empty(),
        "inner service must never receive batched watchtower notification"
    );

    // 2. Local unauthenticated mode: watchtower notifications must also be silently dropped.
    let local_inner = RecordingRpcService::default();
    let local_mw = BiscuitAuthMiddleware {
        headers: HeaderMap::new(),
        inner: local_inner.clone(),
        auth: Arc::new(BiscuitAuth::without_pubkey()),
        enable_auth: false,
    };
    let local_resp = local_mw
        .notification(Notification::new(
            Cow::Borrowed("remove_preimage"),
            Some(Cow::Owned(params)),
        ))
        .await;
    assert!(
        local_resp.is_notification(),
        "local rejected watchtower notification must remain silent per JSON-RPC 2.0"
    );
    assert!(
        local_inner.notifications.lock().unwrap().is_empty(),
        "local inner service must never receive watchtower notification"
    );
}

#[tokio::test]
async fn test_inject_rpc_context_rejects_raw_value_sentinel_without_panicking() {
    use biscuit_auth::KeyPair;
    use jsonrpsee::types::Id;

    // Multi-key object with a lexicographically greater key before the reserved
    // `$serde_json::private::RawValue` key so ingress accepts it and `BTreeMap`
    // sorting moves the sentinel key into first position during re-serialization.
    let crafted_raw = serde_json::value::RawValue::from_string(
        r#"[{"z":1,"$serde_json::private::RawValue":"x"}]"#.to_string(),
    )
    .expect("valid raw json");
    let valid_raw = serde_json::value::RawValue::from_string(
        r#"[{"channel_id":"0x0000000000000000000000000000000000000000000000000000000000000000"}]"#
            .to_string(),
    )
    .expect("valid raw json");

    // 1. Local unauthenticated RPC: `call` must return -32602 Invalid params without panicking.
    let local_inner = RecordingRpcService::default();
    let local_mw = BiscuitAuthMiddleware {
        headers: HeaderMap::new(),
        inner: local_inner.clone(),
        auth: Arc::new(BiscuitAuth::without_pubkey()),
        enable_auth: false,
    };
    let resp = local_mw
        .call(Request::owned(
            "get_watchtower_signing_status".to_string(),
            Some(crafted_raw.clone()),
            Id::Number(1),
        ))
        .await;
    assert_eq!(
        resp.as_error_code(),
        Some(INVALID_PARAMS_CODE),
        "expected JSON-RPC -32602 Invalid params, got {:?}",
        resp.as_error_code()
    );
    assert!(local_inner.calls.lock().unwrap().is_empty());

    // Valid params still forward with injected RpcContext.
    let _ = local_mw
        .call(Request::owned(
            "get_watchtower_signing_status".to_string(),
            Some(valid_raw.clone()),
            Id::Number(2),
        ))
        .await;
    {
        let calls = local_inner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "get_watchtower_signing_status");
        let injected: serde_json::Value =
            serde_json::from_str(calls[0].1.as_deref().unwrap()).unwrap();
        assert_eq!(injected.as_array().unwrap().len(), 2);
    }

    // 2. Authenticated RPC (`read("channels")` permitted on `get_watchtower_signing_status`):
    //    both `call` and `batch` must return -32602 (not -32999 Unauthorized) without panicking.
    let root = KeyPair::new();
    let token = biscuit_auth::Biscuit::builder()
        .code(r#"read("channels");"#)
        .unwrap()
        .build(&root)
        .unwrap()
        .to_base64()
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    let auth = Arc::new(BiscuitAuth::from_pubkey(root.public().to_string()).unwrap());
    let auth_inner = RecordingRpcService::default();
    let auth_mw = BiscuitAuthMiddleware {
        headers,
        inner: auth_inner.clone(),
        auth,
        enable_auth: true,
    };

    let auth_resp = auth_mw
        .call(Request::owned(
            "get_watchtower_signing_status".to_string(),
            Some(crafted_raw.clone()),
            Id::Number(3),
        ))
        .await;
    assert_eq!(
        auth_resp.as_error_code(),
        Some(INVALID_PARAMS_CODE),
        "authenticated call with sentinel key must return -32602, not -32999"
    );
    assert!(auth_inner.calls.lock().unwrap().is_empty());

    // Batch with both a crafted call and a valid call: crafted entry gets -32602, valid call passes.
    let batch = Batch::from(vec![
        Ok(BatchEntry::Call(Request::owned(
            "get_watchtower_signing_status".to_string(),
            Some(crafted_raw),
            Id::Number(4),
        ))),
        Ok(BatchEntry::Call(Request::owned(
            "get_watchtower_signing_status".to_string(),
            Some(valid_raw),
            Id::Number(5),
        ))),
    ]);
    let _ = auth_mw.batch(batch).await;
    assert_eq!(
        *auth_inner.batch_errors.lock().unwrap(),
        vec![INVALID_PARAMS_CODE],
        "batch entry with sentinel key must fail with -32602, not -32999"
    );
    assert_eq!(auth_inner.calls.lock().unwrap().len(), 1);
}
