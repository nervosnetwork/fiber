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

#[derive(Clone, Default)]
struct RecordingRpcService {
    notifications: Arc<std::sync::Mutex<Vec<String>>>,
}

impl RpcServiceT for RecordingRpcService {
    type MethodResponse = MethodResponse;
    type BatchResponse = MethodResponse;
    type NotificationResponse = MethodResponse;

    #[allow(clippy::manual_async_fn)]
    fn call<'a>(
        &self,
        _req: Request<'a>,
    ) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
        async { MethodResponse::notification() }
    }

    fn batch<'a>(&self, batch: Batch<'a>) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        let notifications = self.notifications.clone();
        async move {
            for entry in batch.into_iter() {
                if let Ok(BatchEntry::Notification(n)) = entry {
                    notifications
                        .lock()
                        .unwrap()
                        .push(n.method_name().to_owned());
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
