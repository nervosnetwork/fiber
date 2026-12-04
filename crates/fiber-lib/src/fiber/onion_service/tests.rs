use super::*;

#[tokio::test]
async fn cancellation_stops_stalled_tor_authentication() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stalled Tor controller");
    let service = OnionService {
        key: TorSecretKeyV3::generate(),
        config: OnionServiceConfig {
            onion_private_key_path: String::new(),
            tor_controller: listener
                .local_addr()
                .expect("controller address")
                .to_string(),
            tor_password: None,
            p2p_listen_address: "127.0.0.1:8228".parse().expect("P2P address"),
            onion_external_port: 8228,
        },
    };
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let (reconnect_tx, _reconnect_rx) = tokio::sync::mpsc::unbounded_channel();
    let (ready_tx, _ready_rx) = tokio::sync::oneshot::channel();
    let worker =
        tokio::spawn(async move { service.start(worker_token, reconnect_tx, ready_tx).await });
    let (_connection, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
        .await
        .expect("Tor controller connection started")
        .expect("accept Tor connection");
    token.cancel();
    tokio::time::timeout(Duration::from_millis(500), worker)
        .await
        .expect("onion service stops when cancelled")
        .expect("onion service task completed")
        .expect("onion service exited cleanly");
}
