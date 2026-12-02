use std::sync::Arc;

use ckb_types::{packed::OutPoint, prelude::Entity};
use secp256k1::{PublicKey, SecretKey, XOnlyPublicKey, SECP256K1};
use tokio::sync::RwLock;

use crate::fiber::gossip::GossipMessageStore;
use crate::fiber::graph::NetworkGraph;
use crate::fiber::network::get_chain_hash;
use crate::fiber::{ChannelAnnouncement, FeatureVector, NodeAnnouncement, Privkey};
use crate::generate_store;

use super::{GraphChannelsParams, GraphNodesParams, GraphRpcServerImpl};

fn deterministic_keypair(index: u32) -> (SecretKey, PublicKey) {
    let mut bytes = [0u8; 32];
    bytes[28..32].copy_from_slice(&(index + 1).to_be_bytes());
    let sk = SecretKey::from_slice(&bytes).expect("valid secp256k1 secret key");
    let pk = PublicKey::from_secret_key(SECP256K1, &sk);
    (sk, pk)
}

#[tokio::test]
async fn graph_nodes_and_channels_clamp_limit_and_reject_unbounded_zero() {
    let (store, _dir) = generate_store();
    let (_, local_pk) = deterministic_keypair(0);
    let total_entries: u32 = 505;
    let base_ts: u64 = 1_700_000_000_000;
    let ckb_key = XOnlyPublicKey::from_slice(&[0x01; 32]).expect("valid xonly pubkey");

    for i in 0..total_entries {
        let (sk, pk) = deterministic_keypair(i + 1);
        let privkey: Privkey = sk.into();
        let node_announcement = NodeAnnouncement::new_signed(
            format!("node-{i}").as_str().into(),
            FeatureVector::default(),
            vec![],
            &privkey,
            get_chain_hash(),
            base_ts + u64::from(i),
            0,
            Default::default(),
            env!("CARGO_PKG_VERSION").to_string(),
        );
        store.save_node_announcement(node_announcement);

        let (_, peer_pk) = deterministic_keypair(i + 10_000);
        let (node1, node2) = if pk.serialize() < peer_pk.serialize() {
            (pk, peer_pk)
        } else {
            (peer_pk, pk)
        };
        let mut outpoint_bytes = [0u8; 36];
        outpoint_bytes[0..4].copy_from_slice(&(i + 1).to_be_bytes());
        let channel_outpoint = OutPoint::from_slice(&outpoint_bytes).expect("valid outpoint");
        store.save_channel_announcement(
            base_ts + u64::from(i),
            ChannelAnnouncement {
                chain_hash: get_chain_hash(),
                node1_id: node1.into(),
                node2_id: node2.into(),
                channel_outpoint,
                node1_signature: None,
                node2_signature: None,
                capacity: 1_000_000,
                ckb_key,
                ckb_signature: None,
                udt_type_script: None,
                features: 0,
            },
        );
    }

    let graph = Arc::new(RwLock::new(NetworkGraph::new(
        store.clone(),
        local_pk.into(),
        true,
    )));
    let rpc = GraphRpcServerImpl::new(graph, store);

    // limit = 0 must NOT bypass the cap and dump all 505 rows.
    let zero_nodes = rpc
        .graph_nodes(GraphNodesParams {
            limit: Some(0),
            after: None,
        })
        .await
        .expect("graph_nodes(limit=0)");
    assert_eq!(zero_nodes.nodes.len(), 0);
    assert!(zero_nodes.last_cursor.is_empty());

    let zero_channels = rpc
        .graph_channels(GraphChannelsParams {
            limit: Some(0),
            after: None,
        })
        .await
        .expect("graph_channels(limit=0)");
    assert_eq!(zero_channels.channels.len(), 0);
    assert!(zero_channels.last_cursor.is_empty());

    // limit = u64::MAX and limit = 501 must be clamped to 500.
    for huge in [501u64, u64::MAX] {
        let nodes = rpc
            .graph_nodes(GraphNodesParams {
                limit: Some(huge),
                after: None,
            })
            .await
            .expect("graph_nodes(huge)");
        assert_eq!(
            nodes.nodes.len(),
            500,
            "graph_nodes should clamp limit={huge} to 500"
        );

        let channels = rpc
            .graph_channels(GraphChannelsParams {
                limit: Some(huge),
                after: None,
            })
            .await
            .expect("graph_channels(huge)");
        assert_eq!(
            channels.channels.len(),
            500,
            "graph_channels should clamp limit={huge} to 500"
        );
    }

    // Default (None) returns 500; smaller explicit limit returns exact count.
    let default_nodes = rpc
        .graph_nodes(GraphNodesParams {
            limit: None,
            after: None,
        })
        .await
        .expect("graph_nodes(None)");
    assert_eq!(default_nodes.nodes.len(), 500);

    let small_channels = rpc
        .graph_channels(GraphChannelsParams {
            limit: Some(10),
            after: None,
        })
        .await
        .expect("graph_channels(10)");
    assert_eq!(small_channels.channels.len(), 10);
}
