#![allow(clippy::needless_range_loop)]
use crate::fiber::config::{
    DEFAULT_TLC_EXPIRY_DELTA, MAX_PAYMENT_TLC_EXPIRY_LIMIT, MIN_TLC_EXPIRY_DELTA,
};
use crate::fiber::gossip::GossipMessageStore;
use crate::fiber::graph::GraphChannelStat;
use crate::fiber::graph::NetworkGraph;
use crate::fiber::graph::PathFindError;
use crate::fiber::graph::SendPaymentState;
use crate::fiber::graph::TRAMPOLINE_FORWARDING_ROUTE_DELTA_COUNT;
use crate::fiber::history::{output_direction, SentNode};
use crate::fiber::network::{get_chain_hash, BuildRouterCommand};
use crate::fiber::path::{NodeHeap, NodeHeapElement};
use crate::fiber::payment::{SendPaymentCommand, SendPaymentDataBuilder, SendPaymentDataExt};
use crate::fiber::types::new_channel_update_unsigned;
use crate::fiber::types::TrampolineOnionPacket;
use crate::fiber::{
    ChannelAnnouncement, ChannelUpdateChannelFlags, ChannelUpdateMessageFlags, FeatureVector,
    Hash256, HopHint, HopRequire, NodeAnnouncement, Privkey, Pubkey, RouterHop, SendPaymentData,
    SessionRoute,
};
use crate::invoice::Currency;
use crate::store::Store;
use ckb_types::{
    packed::{OutPoint, Script},
    prelude::Entity,
};
use secp256k1::{PublicKey, SecretKey, XOnlyPublicKey, SECP256K1};
use std::collections::HashMap;
use tracing::debug;

use crate::{
    gen_rand_secp256k1_keypair_tuple, generate_store, init_tracing, now_timestamp_as_millis_u64,
};

// Default tlc expiry delta used in this test environment.
// Should be a value larger than the running duration of the unit tests.
// The value below is 42 minutes.
const TLC_EXPIRY_DELTA_IN_TESTS: u64 = 42 * 60 * 1000;
// Default final tlc expiry delta used in this test environment.
const FINAL_TLC_EXPIRY_DELTA_IN_TESTS: u64 = 43 * 60 * 1000;

fn assert_tlc_expiry_limit_error<T: std::fmt::Debug>(result: Result<T, PathFindError>) {
    let err = result.expect_err("route should reject actual expiry over tlc_expiry_limit");
    let msg = err.to_string();
    assert!(
        msg.contains("tlc_expiry_limit"),
        "unexpected error message: {msg}"
    );
}

fn generate_key_pairs(num: usize) -> Vec<(SecretKey, PublicKey)> {
    let mut keys = vec![];
    for _ in 0..num {
        keys.push(gen_rand_secp256k1_keypair_tuple());
    }
    keys
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(feature = "lsp")]
#[test]
fn test_owned_channel_graph_does_not_load_or_accept_public_gossip() {
    let (store, _dir) = generate_store();
    let (public_secret_key, public_key) = gen_rand_secp256k1_keypair_tuple();
    store.save_node_announcement(NodeAnnouncement::new_signed(
        "public-node".into(),
        FeatureVector::default(),
        vec![],
        &public_secret_key.into(),
        get_chain_hash(),
        now_timestamp_as_millis_u64(),
        0,
        Default::default(),
        env!("CARGO_PKG_VERSION").to_string(),
    ));

    let public_graph = NetworkGraph::new(store.clone(), public_key.into(), true);
    assert_eq!(public_graph.num_of_nodes(), 1);

    let (_, tenant_key) = gen_rand_secp256k1_keypair_tuple();
    let mut tenant_graph =
        NetworkGraph::new_owned_channels(store, tenant_key.into(), public_key.into());
    assert_eq!(tenant_graph.hosted_lsp(), Some(public_key.into()));
    assert_eq!(tenant_graph.num_of_nodes(), 0);
    assert!(!tenant_graph.update_for_messages(vec![
        crate::fiber::types::BroadcastMessageWithTimestamp::NodeAnnouncement(
            NodeAnnouncement::new_signed(
                "another-public-node".into(),
                FeatureVector::default(),
                vec![],
                &public_secret_key.into(),
                get_chain_hash(),
                now_timestamp_as_millis_u64() + 1,
                0,
                Default::default(),
                env!("CARGO_PKG_VERSION").to_string(),
            ),
        ),
    ]));
    assert_eq!(tenant_graph.num_of_nodes(), 0);
}

struct MockNetworkGraph {
    pub keys: Vec<PublicKey>,
    pub secret_keys: Vec<SecretKey>,
    pub edges: Vec<(usize, usize, OutPoint)>,
    pub store: Store,
    pub graph: NetworkGraph<Store>,
}

impl MockNetworkGraph {
    pub fn new(node_num: usize) -> Self {
        let (store, _dir) = generate_store();
        let keypairs = generate_key_pairs(node_num + 1);
        let (secret_key1, public_key1) = keypairs[0];
        store.save_node_announcement(NodeAnnouncement::new_signed(
            "node0".into(),
            FeatureVector::default(),
            vec![],
            &secret_key1.into(),
            get_chain_hash(),
            now_timestamp_as_millis_u64(),
            0,
            Default::default(),
            env!("CARGO_PKG_VERSION").to_string(),
        ));
        for (i, keypair) in keypairs.iter().enumerate().skip(1) {
            let (sk, _pk) = keypair;
            store.save_node_announcement(NodeAnnouncement::new_signed(
                format!("node{i}").as_str().into(),
                FeatureVector::default(),
                vec![],
                &(*sk).into(),
                get_chain_hash(),
                now_timestamp_as_millis_u64(),
                0,
                Default::default(),
                env!("CARGO_PKG_VERSION").to_string(),
            ));
        }
        let mut graph = NetworkGraph::new(store.clone(), public_key1.into(), true);
        graph.always_process_gossip_message = true;

        Self {
            keys: keypairs.iter().map(|x| x.1).collect(),
            secret_keys: keypairs.iter().map(|x| x.0).collect(),
            edges: vec![],
            store,
            graph,
        }
    }

    fn set_source(&mut self, source: PublicKey) {
        self.graph.set_source(source.into());
    }

    pub fn mark_node_failed(&mut self, node: usize) {
        self.graph.mark_node_failed(self.keys[node].into());
    }

    pub fn mark_channel_failed(&mut self, node_a: usize, node_b: usize) {
        let outpoint = self
            .edges
            .iter()
            .find(|(a, b, _)| (*a == node_a && *b == node_b) || (*a == node_b && *b == node_a));
        if let Some((_, _, outpoint)) = outpoint {
            self.graph.mark_channel_failed(outpoint);
        }
    }

    // Add an directed edge from node_a to node_b with the given configuration.
    // The capacity is the capacity of the channel, the fee_rate is the fee rate
    // that node_b will charge when forwarding tlc for node_a. The min_tlc_value
    // is the minimum tlc value that node_b will accept when forwarding tlc for node_a.
    // The udt_type_script is the udt type script of the channel. The other_fee_rate
    // is the fee rate that node_a will charge when forwarding tlc for node_b.
    #[allow(clippy::too_many_arguments)]
    pub fn add_edge_with_config(
        &mut self,
        node_a: usize,
        node_b: usize,
        capacity: Option<u128>,
        fee_rate: Option<u128>,
        min_tlc_value: Option<u128>,
        udt_type_script: Option<Script>,
        other_fee_rate: Option<u128>,
        expiry_delta: Option<u64>,
    ) {
        let public_key1 = self.keys[node_a];
        let public_key2 = self.keys[node_b];
        let node_a_is_node1 = public_key1 < public_key2;
        let idx = self.edges.len() + 1;
        let channel_outpoint = OutPoint::from_slice(&[idx as u8; 36]).unwrap();
        self.edges.push((node_a, node_b, channel_outpoint.clone()));
        let (node_a_key, node_b_key) = if node_a_is_node1 {
            (public_key1, public_key2)
        } else {
            (public_key2, public_key1)
        };
        self.store.save_channel_announcement(
            now_timestamp_as_millis_u64(),
            ChannelAnnouncement {
                chain_hash: get_chain_hash(),
                node1_id: node_a_key.into(),
                node2_id: node_b_key.into(),
                channel_outpoint: channel_outpoint.clone(),
                node1_signature: None,
                node2_signature: None,
                capacity: capacity.unwrap_or(1000),
                ckb_key: XOnlyPublicKey::from_slice([0x01; 32].as_ref()).unwrap(),
                ckb_signature: None,
                udt_type_script,
                features: 0,
            },
        );
        self.store.save_channel_update(new_channel_update_unsigned(
            channel_outpoint.clone(),
            now_timestamp_as_millis_u64(),
            if node_a_is_node1 {
                ChannelUpdateMessageFlags::UPDATE_OF_NODE1
            } else {
                ChannelUpdateMessageFlags::UPDATE_OF_NODE2
            },
            ChannelUpdateChannelFlags::empty(),
            expiry_delta.unwrap_or(TLC_EXPIRY_DELTA_IN_TESTS),
            min_tlc_value.unwrap_or(0),
            fee_rate.unwrap_or(0),
        ));
        if let Some(fee_rate) = other_fee_rate {
            self.store.save_channel_update(new_channel_update_unsigned(
                channel_outpoint.clone(),
                now_timestamp_as_millis_u64(),
                if node_a_is_node1 {
                    ChannelUpdateMessageFlags::UPDATE_OF_NODE2
                } else {
                    ChannelUpdateMessageFlags::UPDATE_OF_NODE1
                },
                ChannelUpdateChannelFlags::empty(),
                22,
                min_tlc_value.unwrap_or(0),
                fee_rate,
            ));
        }
        self.graph.reload_from_store();
    }

    // Add an directed edge from node_a to node_b with the given capacity and fee rate.
    // The fee rate is the fee rate that node_b will charge when forwarding tlc for node_a.
    pub fn add_edge(
        &mut self,
        node_a: usize,
        node_b: usize,
        capacity: Option<u128>,
        fee_rate: Option<u128>,
    ) {
        self.add_edge_with_config(
            node_a,
            node_b,
            capacity,
            fee_rate,
            Some(0),
            None,
            None,
            None,
        );
    }

    pub fn add_edge_udt(
        &mut self,
        node_a: usize,
        node_b: usize,
        capacity: Option<u128>,
        fee_rate: Option<u128>,
        udt_type_script: Script,
    ) {
        self.add_edge_with_config(
            node_a,
            node_b,
            capacity,
            fee_rate,
            Some(0),
            Some(udt_type_script),
            None,
            None,
        );
    }

    pub fn find_path(
        &self,
        source: usize,
        target: usize,
        amount: u128,
        max_fee: u128,
    ) -> Result<Vec<RouterHop>, PathFindError> {
        let source = self.keys[source].into();
        let target = self.keys[target].into();
        self.graph.find_path(
            source,
            target,
            Some(amount),
            Some(max_fee),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            true,
        )
    }

    pub fn find_path_udt(
        &self,
        source: usize,
        target: usize,
        amount: u128,
        max_fee: u128,
        udt_type_script: Script,
    ) -> Result<Vec<RouterHop>, PathFindError> {
        let source = self.keys[source].into();
        let target = self.keys[target].into();
        self.graph.find_path(
            source,
            target,
            Some(amount),
            Some(max_fee),
            Some(udt_type_script),
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            true,
        )
    }

    pub fn build_route_with_expect(&self, payment_state: &SendPaymentState, expect: Vec<usize>) {
        let route = self
            .graph
            .build_route(payment_state.amount, None, None, payment_state);
        assert!(route.is_ok());
        let route = route.unwrap();
        let nodes = route.iter().filter_map(|x| x.next_hop).collect::<Vec<_>>();
        let expecptected_nodes: Vec<Pubkey> = expect
            .iter()
            .map(|x| self.keys[*x].into())
            .collect::<Vec<_>>();
        assert_eq!(nodes, expecptected_nodes);
    }

    pub fn build_route_with_possible_expects(
        &self,
        payment_state: &SendPaymentState,
        expects: &[Vec<usize>],
    ) {
        let route = self
            .graph
            .build_route(payment_state.amount, None, None, payment_state);
        assert!(route.is_ok());
        let route = route.unwrap();
        let nodes = route.iter().filter_map(|x| x.next_hop).collect::<Vec<_>>();
        let expecptected_nodes: Vec<Vec<Pubkey>> = expects
            .iter()
            .map(|x| x.iter().map(|i| self.keys[*i].into()).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert!(expecptected_nodes.contains(&nodes));
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_channel_info() {
    let mut mock_network = MockNetworkGraph::new(1);
    mock_network.add_edge(0, 1, Some(1000), Some(1));
    for i in 1..=mock_network.edges.len() {
        let channel_info = mock_network
            .graph
            .get_channel(&OutPoint::from_slice(&[i as u8; 36]).unwrap());
        assert!(channel_info.is_some());
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_graph_apis() {
    let mut mock_network = MockNetworkGraph::new(4);
    let node1 = mock_network.keys[1];
    let node2 = mock_network.keys[2];
    let node3 = mock_network.keys[3];
    assert!(mock_network.graph.get_node(&node1.into()).is_some());
    assert!(mock_network.graph.get_node(&node2.into()).is_some());

    let node1_channels = mock_network.graph.get_channels_by_peer(node1.into());
    assert_eq!(node1_channels.count(), 0);
    let node2_channels = mock_network.graph.get_channels_by_peer(node2.into());
    assert_eq!(node2_channels.count(), 0);

    mock_network.add_edge(1, 2, Some(1000), Some(1));
    let node1_channels = mock_network.graph.get_channels_by_peer(node1.into());
    assert_eq!(node1_channels.count(), 1);
    let node2_channels = mock_network.graph.get_channels_by_peer(node2.into());
    assert_eq!(node2_channels.count(), 1);

    mock_network.add_edge(1, 3, Some(1000), Some(1));
    let node1_channels = mock_network.graph.get_channels_by_peer(node1.into());
    assert_eq!(node1_channels.count(), 2);

    let node1_channels = mock_network.graph.get_channels_by_peer(node3.into());
    assert_eq!(node1_channels.count(), 1);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_uses_senders_policy_in_both_directions() {
    let mut network = MockNetworkGraph::new(2);
    network.add_edge_with_config(1, 2, None, Some(11), None, None, Some(29), None);
    let a = network.keys[1].into();
    let b = network.keys[2].into();
    let graph = &mut network.graph;
    for (from, to, fee) in [(a, b, 11), (b, a, 29)] {
        assert!(graph
            .get_node_outbounds(from)
            .map(|(peer, _, u)| (peer, u.fee_rate))
            .eq([(to, fee)]));
        assert!(graph
            .get_node_inbounds(to)
            .map(|(src, dst, _, u)| (src, dst, u.fee_rate))
            .eq([(from, to, fee)]));
        let (_, update) = graph.get_outbound_channel_info_and_update(&network.edges[0].2, from);
        assert_eq!(update.unwrap().fee_rate, fee);
    }

    graph.mark_node_failed(b); // Disable only a -> b.
    assert_eq!(graph.get_node_outbounds(a).count(), 0);
    assert_eq!(graph.get_node_inbounds(b).count(), 0);
    assert_eq!(graph.get_node_outbounds(b).count(), 1);
    assert_eq!(graph.get_node_inbounds(a).count(), 1);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_outbound_lookup_distinguishes_missing_update_from_nonmember() {
    let mut network = MockNetworkGraph::new(2);
    network.add_edge(1, 2, None, Some(11));
    let lookup = |index: usize| {
        network
            .graph
            .get_outbound_channel_info_and_update(&network.edges[0].2, network.keys[index].into())
    };
    assert!(matches!(lookup(2), (Some(_), None)));
    assert!(matches!(lookup(0), (None, None)));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_basic() {
    let mut network = MockNetworkGraph::new(4);
    network.add_edge(1, 2, Some(1), Some(2));
    let node2 = network.keys[2];

    let route = network.find_path(1, 2, 100, 1000);
    assert!(route.is_err());

    network.add_edge(1, 2, Some(120), Some(2));
    let route = network.find_path(1, 2, 100, 1000);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route.len(), 1);
    assert_eq!(route[0].target, node2.into());
    assert_eq!(route[0].channel_outpoint, network.edges[1].2);

    let route = network.find_path(1, 3, 10, 100);
    assert!(route.is_err());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_three_nodes() {
    let mut network = MockNetworkGraph::new(3);
    network.add_edge(1, 2, Some(500), Some(2));
    network.add_edge(2, 3, Some(500), Some(2));
    let node2 = network.keys[2];
    let node3 = network.keys[3];

    // Test route from node 1 to node 3
    let route = network.find_path(1, 3, 100, 1000);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route.len(), 2);
    assert_eq!(route[0].target, node2.into());
    assert_eq!(route[1].target, node3.into());
    assert_eq!(route[0].channel_outpoint, network.edges[0].2);
    assert_eq!(route[1].channel_outpoint, network.edges[1].2);

    // Test route from node 1 to node 2
    let route = network.find_path(1, 2, 100, 1000);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route.len(), 1);
    assert_eq!(route[0].target, node2.into());
    assert_eq!(route[0].channel_outpoint, network.edges[0].2);

    // Test route from node 2 to node 3
    let route = network.find_path(2, 3, 100, 1000);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route.len(), 1);
    assert_eq!(route[0].target, node3.into());
    assert_eq!(route[0].channel_outpoint, network.edges[1].2);

    // Test route from node 3 to node 1 (should fail)
    let route = network.find_path(3, 1, 100, 1000);
    assert!(route.is_err());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_with_private_hop_hint() {
    let mut network = MockNetworkGraph::new(3);
    network.add_edge(1, 2, Some(500), Some(0));

    let source = network.keys[1];
    let hint_node = network.keys[2];
    let target = network.keys[3];
    let private_channel_outpoint = OutPoint::from_slice(&[0x42; 36]).unwrap();
    let hop_hints = vec![HopHint {
        pubkey: hint_node.into(),
        channel_outpoint: private_channel_outpoint.clone(),
        fee_rate: 0,
        tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
    }];

    let route = network
        .graph
        .find_path(
            source.into(),
            target.into(),
            Some(100),
            Some(1000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &hop_hints,
            &Default::default(),
            true,
        )
        .expect("private hop hint should be routable");

    assert_eq!(route.len(), 2);
    assert_eq!(route[0].target, hint_node.into());
    assert_eq!(route[0].channel_outpoint, network.edges[0].2);
    assert_eq!(route[1].target, target.into());
    assert_eq!(route[1].channel_outpoint, private_channel_outpoint);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_private_hop_hint_recovers_after_amount_zero_failure() {
    use fiber_types::{
        Attempt, AttemptStatus, Hash256, SessionRoute, SessionRouteNode, TlcErr, TlcErrorCode,
    };

    struct ClearMockedTime;
    impl Drop for ClearMockedTime {
        fn drop(&mut self) {
            crate::clear_mocked_time();
        }
    }
    let _clear_mocked_time = ClearMockedTime;

    let mut network = MockNetworkGraph::new(3);
    network.add_edge(1, 2, Some(1_000_000_000), Some(0));

    let source = network.keys[1];
    let hub = network.keys[2];
    let target = network.keys[3];
    let private_channel_outpoint = OutPoint::new(Hash256::from([0x42; 32]).into(), 0);
    let hop_hints = vec![HopHint {
        pubkey: hub.into(),
        channel_outpoint: private_channel_outpoint.clone(),
        fee_rate: 0,
        tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
    }];

    let initial_route = network
        .graph
        .find_path(
            source.into(),
            target.into(),
            Some(1_000_000),
            Some(100_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &hop_hints,
            &Default::default(),
            true,
        )
        .expect("initial private hop hint should be routable");
    assert_eq!(initial_route.len(), 2);

    let t0 = now_timestamp_as_millis_u64();
    let attempt = Attempt {
        upstream_tlc_key: None,
        id: 1,
        hash: Hash256::default(),
        try_limit: 3,
        tried_times: 1,
        payment_hash: Hash256::default(),
        route: SessionRoute {
            nodes: vec![
                SessionRouteNode {
                    pubkey: source.into(),
                    amount: initial_route[0].amount_received,
                    channel_outpoint: initial_route[0].channel_outpoint.clone(),
                },
                SessionRouteNode {
                    pubkey: hub.into(),
                    amount: initial_route[1].amount_received,
                    channel_outpoint: initial_route[1].channel_outpoint.clone(),
                },
                SessionRouteNode {
                    pubkey: target.into(),
                    amount: initial_route[1].amount_received,
                    channel_outpoint: OutPoint::default(),
                },
            ],
        },
        route_hops: vec![],
        session_key: [0; 32],
        preimage: None,
        created_at: t0,
        last_updated_at: t0,
        last_error: None,
        status: AttemptStatus::Created,
    };

    // Simulate UnknownNextPeer reported by hub (index 1) for the private hop hint (amount = 0).
    let need_retry = network.graph.record_attempt_fail_at_hop(
        &attempt,
        TlcErr::new(TlcErrorCode::UnknownNextPeer),
        1,
    );
    assert!(need_retry);

    let fail_ts = now_timestamp_as_millis_u64();
    crate::set_mocked_time(fail_ts);

    // Immediately after failure and throughout the 60s min_fail_relax_interval cooldown,
    // pathfinding skips the failed hop hint. Use `t0` (captured before recording the failure, so
    // `t0 <= fail_time`) to avoid a 1ms wall-clock skew flake at the exact 59_999ms boundary.
    for elapsed in [0_u64, 30_000, 59_999] {
        crate::set_mocked_time(t0 + elapsed);
        let blocked = network.graph.find_path(
            source.into(),
            target.into(),
            Some(1_000_000),
            Some(100_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &hop_hints,
            &Default::default(),
            true,
        );
        assert!(blocked.is_err());
    }

    // After 1 minute (instead of ~7-9 hours), both 0.01 CKB and 1 CKB can probe the hop hint again.
    crate::set_mocked_time(fail_ts + 60_000);
    for amount in [1_000_000_u128, 100_000_000_u128] {
        let route = network
            .graph
            .find_path(
                source.into(),
                target.into(),
                Some(amount),
                Some(100_000),
                None,
                FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
                MAX_PAYMENT_TLC_EXPIRY_LIMIT,
                false,
                &hop_hints,
                &Default::default(),
                true,
            )
            .expect("private hop hint should recover after brief backoff");
        assert_eq!(route.len(), 2);
        assert_eq!(route[1].channel_outpoint, private_channel_outpoint);
    }

    // When a healthy alternative hop hint is also available, pathfinding still prefers it over
    // the recently failed hop hint.
    let healthy_outpoint = OutPoint::from_slice(&[0x43; 36]).unwrap();
    let two_hints = vec![
        hop_hints[0].clone(),
        HopHint {
            pubkey: hub.into(),
            channel_outpoint: healthy_outpoint.clone(),
            fee_rate: 0,
            tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
        },
    ];
    let route = network
        .graph
        .find_path(
            source.into(),
            target.into(),
            Some(1_000_000),
            Some(100_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &two_hints,
            &Default::default(),
            true,
        )
        .expect("healthy hop hint should be routable");
    assert_eq!(route[1].channel_outpoint, healthy_outpoint);

    // Once a small payment succeeds over the recovered hop hint, larger amounts also succeed
    // without being capped at small_amount + 1.
    network.graph.record_attempt_success(&attempt);
    let route_after_success = network
        .graph
        .find_path(
            source.into(),
            target.into(),
            Some(100_000_000),
            Some(100_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &hop_hints,
            &Default::default(),
            true,
        )
        .expect("larger payment should succeed once amount-0 failure is cleared");
    assert_eq!(
        route_after_success[1].channel_outpoint,
        private_channel_outpoint
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_fee() {
    let mut network = MockNetworkGraph::new(5);

    network.add_edge(1, 2, Some(1000), Some(30000));
    // means node 2 will charge fee_rate 10000 when forwarding tlc

    network.add_edge(2, 4, Some(1000), Some(10000));

    network.add_edge(1, 3, Some(1000), Some(30000));
    // means node 3 will charge fee_rate 30000 when forwarding tlc
    network.add_edge(3, 4, Some(1000), Some(30000));

    let route = network.find_path(1, 4, 100, 1000);

    assert!(route.is_ok());
    let route = route.unwrap();
    eprintln!("route: {:?}", route);

    // make sure we choose the path with lower fees
    assert_eq!(route.len(), 2);

    // assert we choose the second path
    assert_eq!(route[0].channel_outpoint, network.edges[0].2);
    assert_eq!(route[1].channel_outpoint, network.edges[1].2);

    // assert that we have the correct amount received
    assert_eq!(route[0].amount_received, 101);
    assert_eq!(route[1].amount_received, 100);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_expiry() {
    let mut network = MockNetworkGraph::new(5);

    network.add_edge(1, 2, Some(1000), Some(10000));
    // means node 2 will charge fee_rate 10000 when forwarding tlc
    network.add_edge(2, 3, Some(1000), Some(30000));

    let route = network.find_path(1, 3, 100, 1000);

    assert!(route.is_ok());
    let route = route.unwrap();
    eprintln!("route: {:?}", route);

    // make sure we choose the path with lower fees
    assert_eq!(route.len(), 2);
    // assert we choose the second path
    assert_eq!(
        route[0].incoming_tlc_expiry - route[1].incoming_tlc_expiry,
        TLC_EXPIRY_DELTA_IN_TESTS
    );
    assert_eq!(
        route[1].incoming_tlc_expiry,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_direct_linear() {
    let mut network = MockNetworkGraph::new(6);

    network.add_edge(1, 2, Some(1000), Some(4));
    network.add_edge(2, 3, Some(1000), Some(3));
    network.add_edge(3, 4, Some(1000), Some(2));
    network.add_edge(4, 5, Some(1000), Some(1));

    let route = network.find_path(1, 5, 100, 1000);

    assert!(route.is_ok());
    let route = route.unwrap();

    assert_eq!(route.len(), 4);
    assert_eq!(route[0].channel_outpoint, network.edges[0].2);
    assert_eq!(route[1].channel_outpoint, network.edges[1].2);
    assert_eq!(route[2].channel_outpoint, network.edges[2].2);
    assert_eq!(route[3].channel_outpoint, network.edges[3].2);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_cycle() {
    let mut network = MockNetworkGraph::new(6);

    network.add_edge(1, 2, Some(1000), Some(4));
    network.add_edge(2, 3, Some(1000), Some(3));
    network.add_edge(3, 1, Some(1000), Some(2));

    let route = network.find_path(1, 3, 100, 1000);

    assert!(route.is_ok());

    network.add_edge(3, 4, Some(1000), Some(2));
    network.add_edge(4, 5, Some(1000), Some(1));

    let route = network.find_path(1, 5, 100, 1000);
    assert!(route.is_ok());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_cycle_in_middle() {
    let mut network = MockNetworkGraph::new(6);

    network.add_edge(1, 2, Some(1000), Some(4));

    network.add_edge(2, 3, Some(1000), Some(3));
    network.add_edge(3, 4, Some(1000), Some(2));
    network.add_edge(4, 2, Some(1000), Some(2));

    network.add_edge(4, 5, Some(1000), Some(1));

    let route = network.find_path(1, 5, 100, 1000);
    assert!(route.is_ok());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_loop_exit() {
    let mut network = MockNetworkGraph::new(6);

    // node2 and node3 are connected with each other, node1 is disconnected
    network.add_edge(2, 3, Some(1000), Some(3));
    network.add_edge(3, 2, Some(1000), Some(2));

    let route = network.find_path(1, 3, 100, 1000);
    assert!(route.is_err());

    // now add a path from node1 to node2, so that node1 can reach node3
    network.add_edge(1, 2, Some(1000), Some(4));
    let route = network.find_path(1, 3, 100, 1000);
    assert!(route.is_ok());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_amount_failed() {
    let mut network = MockNetworkGraph::new(6);

    network.add_edge(1, 2, Some(1000), Some(4));
    network.add_edge(2, 3, Some(1000), Some(4));
    network.add_edge(3, 4, Some(1000), Some(4));
    network.add_edge(4, 5, Some(1000), Some(1));

    let route = network.find_path(1, 5, 1000, 10);
    assert!(route.is_err());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_insufficient_outbound_liquidity_non_mpp() {
    // For a non-MPP payment the whole amount must flow through a single channel from
    // the source.  If every outbound channel from source has less capacity than the
    // requested amount, build_route should return InsufficientBalance early.
    let mut network = MockNetworkGraph::new(5);

    // Source node is 1.  It has one outbound channel with capacity 100.
    network.add_edge(1, 2, Some(100), Some(1));
    // There is also a longer path via node 3, but its first hop is still capacity 100.
    network.add_edge(1, 3, Some(100), Some(1));
    network.add_edge(3, 2, Some(1000), Some(1));

    let source = network.keys[1];
    let target = network.keys[2];
    network.set_source(source);

    // Trying to pay 500 should fail early because max outbound from source is 100.
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(target.into(), 500, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(10))
            .build()
            .expect("valid payment_data")
            .into();
    let result = network.graph.build_route(500, None, None, &payment_state);
    assert!(
        matches!(result, Err(PathFindError::InsufficientBalance(_))),
        "expected InsufficientBalance, got {:?}",
        result
    );
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("max outbound liquidity"),
        "Expected 'max outbound liquidity' in: {err_msg}"
    );

    // Adding a channel from source with sufficient capacity makes the payment possible.
    network.add_edge(1, 4, Some(1000), Some(1));
    network.add_edge(4, 2, Some(1000), Some(1));
    let result = network.graph.build_route(500, None, None, &payment_state);
    assert!(result.is_ok(), "expected Ok, got {:?}", result);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_insufficient_outbound_liquidity_mpp() {
    // For an MPP payment the amount can be split across multiple channels, so the
    // relevant bound is the *total* outbound liquidity from source, not the max single
    // channel.  If the total is still insufficient, build_route should fail early.
    let mut network = MockNetworkGraph::new(4);

    // Source node is 1.  It has two channels, each with capacity 300.
    network.add_edge(1, 2, Some(300), Some(1));
    network.add_edge(1, 3, Some(300), Some(1));
    network.add_edge(2, 4, Some(1000), Some(1));
    network.add_edge(3, 4, Some(1000), Some(1));

    let source = network.keys[1];
    let target = network.keys[4];
    network.set_source(source);

    // Build MPP-enabled payment data (allow_mpp=true, max_parts=4).
    let mpp_payment = |amount: u128| -> SendPaymentState {
        SendPaymentDataBuilder::new(target.into(), amount, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .allow_mpp(true)
            .max_parts(Some(4))
            .max_fee_amount(Some(100))
            .build()
            .expect("valid payment_data")
            .into()
    };

    // Paying 700 (> single channel 300 but <= total 2×300=600) should fail early for non-MPP…
    let non_mpp: SendPaymentState =
        SendPaymentDataBuilder::new(target.into(), 700, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(100))
            .build()
            .expect("valid payment_data")
            .into();
    let result = network.graph.build_route(700, None, None, &non_mpp);
    assert!(
        matches!(result, Err(PathFindError::InsufficientBalance(_))),
        "non-MPP expected InsufficientBalance, got {:?}",
        result
    );

    // …but should be allowed to proceed with MPP (total 600 >= 500).
    // The early-fail check should NOT return InsufficientBalance here (it may
    // return NoPathFound for other reasons unrelated to the early-fail check).
    let ps = mpp_payment(500);
    let result = network.graph.build_route(500, Some(1), None, &ps);
    assert!(
        !matches!(result, Err(PathFindError::InsufficientBalance(_))),
        "MPP 500 must not be rejected by early-fail when total outbound (600) >= amount (500), got {:?}",
        result
    );

    // Paying 700 total with MPP also fails: total outbound is only 600.
    let ps = mpp_payment(700);
    let result = network.graph.build_route(700, Some(1), None, &ps);
    assert!(
        matches!(result, Err(PathFindError::InsufficientBalance(_))),
        "MPP 700 expected InsufficientBalance, got {:?}",
        result
    );
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("total outbound liquidity"),
        "Expected 'total outbound liquidity' in: {err_msg}"
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_optimal_path() {
    let mut network = MockNetworkGraph::new(6);

    // Longer path with lower total fee
    network.add_edge(1, 2, Some(2000), Some(10000));
    network.add_edge(2, 3, Some(2000), Some(10000));
    network.add_edge(3, 4, Some(2000), Some(10000));
    network.add_edge(4, 5, Some(2000), Some(10000));

    // Path with insufficient capacity
    network.add_edge(1, 6, Some(500), Some(10000));
    network.add_edge(6, 5, Some(500), Some(10000));

    // Check that the algorithm chose the longer path with lower fees
    let route = network.find_path(1, 5, 1000, 1000).unwrap();
    assert_eq!(route.len(), 4);
    for (i, edge_index) in (0..=3).enumerate() {
        assert_eq!(route[i].channel_outpoint, network.edges[edge_index].2);
    }

    // Test with a smaller amount that allows using the direct path
    let small_route = network.find_path(1, 5, 100, 100);
    assert!(small_route.is_ok());
    let small_route = small_route.unwrap();

    // Check that the algorithm chose the direct path for a smaller amount
    assert_eq!(small_route.len(), 2);
    assert_eq!(small_route[0].channel_outpoint, network.edges[4].2);
    assert_eq!(small_route[1].channel_outpoint, network.edges[5].2);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_router_is_ok_with_fee_rate() {
    let mut network = MockNetworkGraph::new(6);

    // Direct path with high fee, but there are no middle hop nodes, so there will be no fee
    network.add_edge(1, 5, Some(2000), Some(50000));

    // Longer path with lower total fee
    network.add_edge(1, 2, Some(2000), Some(10000));
    // this node has a very low fee rate
    network.add_edge(2, 3, Some(2000), Some(1));
    network.add_edge(3, 4, Some(2000), Some(10000));
    network.add_edge(4, 5, Some(2000), Some(10000));

    // check the fee rate
    let source = network.keys[1];
    network.set_source(source);
    let node5 = network.keys[5];

    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node5.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    let amounts = route.iter().map(|x| x.amount).collect::<Vec<_>>();
    assert_eq!(amounts, vec![1000, 1000]);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_trampoline_routing_no_sender_precheck_to_final() {
    init_tracing();

    // Topology:
    //   sender(A)=node1  --(public channel)-->  trampoline(C)=node2
    //   final(D)=node3 is unreachable from A (and from the graph) on purpose.
    // Expectation: with explicit trampoline_hops, A only needs to find A->C,
    // and should NOT pre-check whether C can reach D.
    let mut network = MockNetworkGraph::new(3);

    let sender = network.keys[1];
    network.set_source(sender);
    let trampoline = network.keys[2];
    let final_recipient = network.keys[3];

    // Only A<->C exists. D is intentionally disconnected.
    network.add_edge(1, 2, Some(10_000), Some(0));

    let mut payment_data =
        SendPaymentDataBuilder::new(final_recipient.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(500))
            .build()
            .expect("valid payment_data");

    // Without trampoline: no route to final recipient.
    let payment_state: SendPaymentState = payment_data.clone().into();
    assert!(network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state,)
        .is_err());

    // With trampoline: should succeed by routing to C only.
    payment_data.trampoline_hops = Some(vec![trampoline.into()]);
    let payment_state: SendPaymentState = payment_data.clone().into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state)
        .expect("trampoline route should be built");

    assert_eq!(route.len(), 2);
    assert_eq!(route[0].next_hop, Some(trampoline.into()));
    assert!(route[0].amount >= payment_state.amount);

    let last = route.last().expect("last hop");
    assert!(last.next_hop.is_none());
    let trampoline_bytes = last
        .trampoline_onion()
        .expect("trampoline payload should be present");
    // The payload is now an inner trampoline onion packet.
    assert!(
        TrampolineOnionPacket::new(trampoline_bytes)
            .into_sphinx_onion_packet()
            .is_ok(),
        "trampoline_onion should be a valid sphinx onion packet"
    );
    // The amount sent to the trampoline includes the remaining fee budget.
    // With 1000 amount and 500 max fee, we expect 1500.
    assert_eq!(last.amount, 1500);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_trampoline_routing_outer_route_fee_is_deducted_from_budget() {
    init_tracing();

    // Topology:
    //   sender(A)=node1 --(public)--> relay(B)=node2 --(public)--> trampoline(C)=node3
    //   final(D)=node4 is intentionally disconnected from the graph.
    //
    // The B->C forwarding fee must consume part of max_fee_amount before the remaining
    // budget is allocated to the inner trampoline payload.
    let mut network = MockNetworkGraph::new(4);
    network.graph.set_fixed_rand_expiry_delta(0);

    let sender = network.keys[1];
    network.set_source(sender);
    let relay = network.keys[2];
    let trampoline = network.keys[3];
    let final_recipient = network.keys[4];

    network.add_edge(1, 2, Some(10_000), Some(0));
    network.add_edge(2, 3, Some(10_000), Some(10_000));

    let final_amount: u128 = 1000;
    let max_fee_amount: u128 = 20;
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(final_recipient.into(), final_amount, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(max_fee_amount))
            .trampoline_hops(Some(vec![trampoline.into()]))
            .build()
            .expect("valid payment_data")
            .into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state)
        .expect("trampoline route should be built");

    assert_eq!(route.len(), 3);
    assert_eq!(route[0].next_hop, Some(relay.into()));
    assert_eq!(route[1].next_hop, Some(trampoline.into()));
    assert!(route.last().unwrap().trampoline_onion().is_some());

    let amounts = route.iter().map(|hop| hop.amount).collect::<Vec<_>>();
    assert_eq!(amounts, vec![1020, 1009, 1009]);

    assert_eq!(route.first().unwrap().amount - final_amount, max_fee_amount);
    assert_eq!(route[0].amount - route[1].amount, 11);
    assert_eq!(route[1].amount - final_amount, 9);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_trampoline_routing_outer_route_fee_can_exhaust_inner_budget() {
    init_tracing();

    let mut network = MockNetworkGraph::new(4);
    network.graph.set_fixed_rand_expiry_delta(0);

    let sender = network.keys[1];
    network.set_source(sender);
    let trampoline = network.keys[3];
    let final_recipient = network.keys[4];

    network.add_edge(1, 2, Some(10_000), Some(0));
    network.add_edge(2, 3, Some(10_000), Some(10_000));

    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(final_recipient.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(11))
            .trampoline_hops(Some(vec![trampoline.into()]))
            .build()
            .expect("valid payment_data")
            .into();

    let err = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state)
        .expect_err("outer route fee should leave insufficient inner trampoline budget");
    let msg = err.to_string();
    assert!(
        msg.contains("recommend_minimal_fee=12") && msg.contains("current_fee=11"),
        "unexpected error: {msg}"
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_router_fee_rate_optimize() {
    let mut network = MockNetworkGraph::new(10);

    // Direct path with low total fee rate
    network.add_edge(1, 6, Some(2000), Some(50000));
    network.add_edge(6, 5, Some(2000), Some(50000));

    // Longer path with lower total fee
    network.add_edge(1, 2, Some(2000), Some(10000));
    network.add_edge(2, 3, Some(2000), Some(20000));
    network.add_edge(3, 4, Some(2000), Some(30000));
    network.add_edge(4, 5, Some(2000), Some(40000));

    // check the fee rate
    let source = network.keys[1];
    network.set_source(source);
    let node5 = network.keys[5];

    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node5.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    let amounts = route.iter().map(|x| x.amount).collect::<Vec<_>>();
    assert_eq!(amounts, vec![1050, 1000, 1000]);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_trampoline_routing_trampoline_hops_specified() {
    init_tracing();

    // Topology:
    //   sender(A)=node1 --(public)--> t1=node2 --(public)--> t2=node3 --(public)--> t3=node4
    //   final=node5 is intentionally disconnected from the graph.
    // Expectation: build_route succeeds by routing to t1, and the inner trampoline onion encodes
    // the explicit chain t1->t2->t3->final.
    let mut network = MockNetworkGraph::new(5);

    // Make expiries deterministic for assertions.
    network.graph.set_fixed_rand_expiry_delta(0);

    let sender = network.keys[1];
    network.set_source(sender);
    let t1 = network.keys[2];
    let t2 = network.keys[3];
    let t3 = network.keys[4];
    let final_recipient = network.keys[5];

    network.add_edge(1, 2, Some(10_000), Some(0));
    network.add_edge(2, 3, Some(10_000), Some(0));
    network.add_edge(3, 4, Some(10_000), Some(0));

    let payment_hash = Hash256::default();
    let mut payment_data = SendPaymentDataBuilder::new(final_recipient.into(), 1000, payment_hash)
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(500))
        .trampoline_hops(Some(vec![t1.into(), t2.into(), t3.into()]))
        .build()
        .expect("valid payment_data");

    let before = now_timestamp_as_millis_u64();
    let payment_state: SendPaymentState = payment_data.clone().into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state)
        .expect("trampoline route should be built");
    let after = now_timestamp_as_millis_u64();

    // The expiry to the first trampoline must include the forwarding-route budget for
    // each remaining trampoline segment.
    let base_final = FINAL_TLC_EXPIRY_DELTA_IN_TESTS.max(MIN_TLC_EXPIRY_DELTA);
    let segment_budget =
        TRAMPOLINE_FORWARDING_ROUTE_DELTA_COUNT * DEFAULT_TLC_EXPIRY_DELTA + MIN_TLC_EXPIRY_DELTA;
    let remaining_segments = payment_state
        .trampoline_hops
        .as_ref()
        .expect("trampoline_hops")
        .len() as u64;
    let expected_delta = base_final + remaining_segments * segment_budget;
    let last_expiry = route.last().expect("last hop").expiry;
    assert!(
        last_expiry >= before + expected_delta && last_expiry <= after + expected_delta,
        "last_expiry={last_expiry} expected_delta={expected_delta} now=[{before},{after}]"
    );

    // outer route should only reach t1
    assert_eq!(route.len(), 2);
    assert_eq!(route[0].next_hop, Some(t1.into()));

    let last = route.last().expect("last hop");
    let trampoline_bytes = last
        .trampoline_onion()
        .expect("trampoline payload should be present");

    let assoc = Some(payment_hash.as_ref());

    // Peel inner trampoline onion hop-by-hop and validate the chain.
    let peeled1 = TrampolineOnionPacket::new(trampoline_bytes)
        .peel(&Privkey(network.secret_keys[2]), assoc, SECP256K1)
        .expect("peel t1");
    assert!(matches!(
        peeled1.current,
        crate::fiber::types::TrampolineHopPayload::Forward { next_node_id, tlc_expiry_limit, .. }
            if next_node_id == t2.into() && tlc_expiry_limit == payment_state.tlc_expiry_limit
    ));

    let peeled2 = peeled1
        .next
        .expect("next packet to t2")
        .peel(&Privkey(network.secret_keys[3]), assoc, SECP256K1)
        .expect("peel t2");
    assert!(matches!(
        peeled2.current,
        crate::fiber::types::TrampolineHopPayload::Forward { next_node_id, tlc_expiry_limit, .. }
            if next_node_id == t3.into() && tlc_expiry_limit == payment_state.tlc_expiry_limit
    ));

    let peeled3 = peeled2
        .next
        .expect("next packet to t3")
        .peel(&Privkey(network.secret_keys[4]), assoc, SECP256K1)
        .expect("peel t3");
    assert!(matches!(
        peeled3.current,
        crate::fiber::types::TrampolineHopPayload::Forward { next_node_id, tlc_expiry_limit, .. }
            if next_node_id == final_recipient.into() && tlc_expiry_limit == payment_state.tlc_expiry_limit
    ));

    let peeled_final = peeled3
        .next
        .expect("next packet to final")
        .peel(&Privkey(network.secret_keys[5]), assoc, SECP256K1)
        .expect("peel final");
    assert!(matches!(
        peeled_final.current,
        crate::fiber::types::TrampolineHopPayload::Final { .. }
    ));
    assert!(peeled_final.next.is_none());

    // sanity: shortening trampoline_hops should shorten the chain (t1->final).
    payment_data.trampoline_hops = Some(vec![t1.into()]);
    let payment_state: SendPaymentState = payment_data.clone().into();
    let route_short = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state)
        .expect("trampoline route should be built");
    let trampoline_short = route_short.last().unwrap().trampoline_onion().unwrap();
    let peeled_short_1 = TrampolineOnionPacket::new(trampoline_short)
        .peel(&Privkey(network.secret_keys[2]), assoc, SECP256K1)
        .expect("peel short t1");
    assert!(matches!(
        peeled_short_1.current,
        crate::fiber::types::TrampolineHopPayload::Forward { next_node_id, tlc_expiry_limit, .. }
            if next_node_id == final_recipient.into() && tlc_expiry_limit == payment_state.tlc_expiry_limit
    ));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_trampoline_routing_tlc_expiry_limit_too_small_fails() {
    init_tracing();

    // Topology: sender(A)=node1 --(public)--> t1=node2 --(public)--> t2=node3 --(public)--> t3=node4
    // final=node5 disconnected. We set tlc_expiry_limit too small for the required trampoline slack.
    let mut network = MockNetworkGraph::new(5);
    network.graph.set_fixed_rand_expiry_delta(0);

    let sender = network.keys[1];
    network.set_source(sender);
    let t1 = network.keys[2];
    let t2 = network.keys[3];
    let t3 = network.keys[4];
    let final_recipient = network.keys[5];

    network.add_edge(1, 2, Some(10_000), Some(0));
    network.add_edge(2, 3, Some(10_000), Some(0));
    network.add_edge(3, 4, Some(10_000), Some(0));

    // Set a limit that is smaller than the per-segment trampoline forwarding budget.
    let base_final = FINAL_TLC_EXPIRY_DELTA_IN_TESTS.max(MIN_TLC_EXPIRY_DELTA);
    let segment_budget =
        TRAMPOLINE_FORWARDING_ROUTE_DELTA_COUNT * DEFAULT_TLC_EXPIRY_DELTA + MIN_TLC_EXPIRY_DELTA;
    let too_small_limit = base_final + 3 * segment_budget - 1;

    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(final_recipient.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(too_small_limit)
            .max_fee_amount(Some(500))
            .trampoline_hops(Some(vec![t1.into(), t2.into(), t3.into()]))
            .build()
            .expect("valid payment_data")
            .into();

    let err = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state)
        .expect_err("should fail due to tlc_expiry_limit too small for trampoline slack");
    let msg = err.to_string();
    assert!(
        msg.contains("trampoline tlc_expiry_delta exceeds tlc_expiry_limit"),
        "unexpected error: {msg}"
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_trampoline_routing_service_fee_budget_too_low_fails() {
    init_tracing();

    // Topology: sender(A)=node1 -> t1=node2 (public). final=node3 disconnected.
    // With an explicit trampoline hop fee_rate, if max_fee_amount is too low to cover
    // trampoline service fees, building the trampoline route should fail.
    let mut network = MockNetworkGraph::new(3);
    network.graph.set_fixed_rand_expiry_delta(0);

    let sender = network.keys[1];
    network.set_source(sender);
    let t1 = network.keys[2];
    let final_recipient = network.keys[3];

    network.add_edge(1, 2, Some(10_000), Some(0));

    let hop: Pubkey = t1.into();

    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(final_recipient.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(0))
            .trampoline_hops(Some(vec![hop]))
            .build()
            .expect("valid payment_data")
            .into();

    let err = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state)
        .expect_err("should fail due to insufficient max_fee_amount for service fees");
    let msg = err.to_string();
    assert!(
        msg.contains("max_fee_amount is too low for trampoline routing"),
        "unexpected error: {msg}"
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_trampoline_routing_fee_rate_explicit_zero_allows_zero_fee_budget() {
    init_tracing();

    // If trampoline hop fee_rate is explicitly set to 0. With max_fee_amount=0,
    // building a trampoline route should still succeed (route only needs to reach the first trampoline).
    let mut network = MockNetworkGraph::new(3);
    network.graph.set_fixed_rand_expiry_delta(0);

    let sender = network.keys[1];
    network.set_source(sender);
    let t1 = network.keys[2];
    let final_recipient = network.keys[3];

    network.add_edge(1, 2, Some(10_000), Some(0));

    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(final_recipient.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(0))
            .trampoline_hops(Some(vec![t1.into()]))
            .build()
            .expect("valid payment_data")
            .into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    let err = route.unwrap_err().to_string();
    debug!("route err: {}", err);
    assert!(err.contains("max_fee_amount is too low for trampoline routing"));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_trampoline_routing_fee_fields_match_precompute() {
    init_tracing();

    // Topology:
    //   sender(A)=node1 --(public)--> t1=node2 --(public)--> t2=node3 --(public)--> t3=node4
    //   final=node5 disconnected.
    // We validate that the inner trampoline onion encodes:
    // - amount_to_forward ladder derived from per-hop fee_rate
    // - build_max_fee_amount derived from remaining fee budget allocation.
    let mut network = MockNetworkGraph::new(5);
    network.graph.set_fixed_rand_expiry_delta(0);

    let sender = network.keys[1];
    network.set_source(sender);
    let t1 = network.keys[2];
    let t2 = network.keys[3];
    let t3 = network.keys[4];
    let final_recipient = network.keys[5];

    network.add_edge(1, 2, Some(10_000), Some(0));
    network.add_edge(2, 3, Some(10_000), Some(0));
    network.add_edge(3, 4, Some(10_000), Some(0));

    let payment_hash = Hash256::default();
    let final_amount: u128 = 1000;
    let max_fee_amount: u128 = 15;

    let h1: Pubkey = t1.into();
    let h2: Pubkey = t2.into();
    let h3: Pubkey = t3.into();

    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(final_recipient.into(), final_amount, payment_hash)
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(max_fee_amount))
            .trampoline_hops(Some(vec![h1, h2, h3]))
            .build()
            .expect("valid payment_data")
            .into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state)
        .expect("trampoline route should be built");
    assert_eq!(route.len(), 2);
    assert_eq!(route[0].next_hop, Some(t1.into()));

    // Compute expected values following `NetworkGraph::find_trampoline_route` logic.
    let hops = [h1, h2, h3];
    let mut fees = vec![0u128; hops.len()];
    let remaining_fee = max_fee_amount;
    let slots = fees.len() as u128;
    let base = remaining_fee / slots;
    let remainder = (remaining_fee % slots) as usize;
    fees.iter_mut().for_each(|b| *b = base);
    for fee in fees.iter_mut().take(remainder) {
        *fee = fee.saturating_add(1);
    }

    let mut forward_amounts = vec![0u128; hops.len()];
    for idx in 0..hops.len() {
        forward_amounts[idx] = final_amount + fees[(idx + 1)..].iter().sum::<u128>();
    }

    let mut exp_build_max_fee_amounts = vec![0u128; hops.len()];
    for idx in 0..hops.len() {
        exp_build_max_fee_amounts[idx] = fees.get(idx).copied().unwrap_or(0);
    }

    let assoc = Some(payment_hash.as_ref());
    let trampoline_bytes = route.last().unwrap().trampoline_onion().unwrap();

    let peeled1 = TrampolineOnionPacket::new(trampoline_bytes)
        .peel(&Privkey(network.secret_keys[2]), assoc, SECP256K1)
        .expect("peel t1");
    match peeled1.current {
        crate::fiber::types::TrampolineHopPayload::Forward {
            next_node_id,
            amount_to_forward,
            build_max_fee_amount,
            ..
        } => {
            assert_eq!(next_node_id, t2.into());
            assert_eq!(amount_to_forward, forward_amounts[0]);
            assert_eq!(build_max_fee_amount, exp_build_max_fee_amounts[0]);
        }
        other => panic!("unexpected payload at t1: {other:?}"),
    }

    let peeled2 = peeled1
        .next
        .unwrap()
        .peel(&Privkey(network.secret_keys[3]), assoc, SECP256K1)
        .expect("peel t2");
    match peeled2.current {
        crate::fiber::types::TrampolineHopPayload::Forward {
            next_node_id,
            amount_to_forward,
            build_max_fee_amount,
            ..
        } => {
            assert_eq!(next_node_id, t3.into());
            assert_eq!(amount_to_forward, forward_amounts[1]);
            assert_eq!(build_max_fee_amount, exp_build_max_fee_amounts[1]);
        }
        other => panic!("unexpected payload at t2: {other:?}"),
    }

    let peeled3 = peeled2
        .next
        .unwrap()
        .peel(&Privkey(network.secret_keys[4]), assoc, SECP256K1)
        .expect("peel t3");
    match peeled3.current {
        crate::fiber::types::TrampolineHopPayload::Forward {
            next_node_id,
            amount_to_forward,
            build_max_fee_amount,
            ..
        } => {
            assert_eq!(next_node_id, final_recipient.into());
            assert_eq!(amount_to_forward, forward_amounts[2]);
            assert_eq!(build_max_fee_amount, exp_build_max_fee_amounts[2]);
        }
        other => panic!("unexpected payload at t3: {other:?}"),
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_router_no_fee_with_direct_pay() {
    let mut network = MockNetworkGraph::new(10);

    network.add_edge(1, 5, Some(2000), Some(50000));

    // check the fee rate
    let source = network.keys[1];
    network.set_source(source);
    let node5 = network.keys[5];
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node5.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    let amounts = route.iter().map(|x| x.amount).collect::<Vec<_>>();
    assert_eq!(amounts, vec![1000, 1000]);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_err() {
    let mut network = MockNetworkGraph::new(6);
    let node1 = network.keys[1];

    network.add_edge(1, 2, Some(1000), Some(4));
    let route = network.find_path(1, 1, 100, 1000);
    assert!(route.is_err());

    let no_exits_public_key = network.keys[0];
    let route = network.graph.find_path(
        node1.into(),
        no_exits_public_key.into(),
        Some(100),
        Some(1000),
        None,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        MAX_PAYMENT_TLC_EXPIRY_LIMIT,
        false,
        &[],
        &Default::default(),
        true,
    );
    assert!(route.is_err());

    let route = network.graph.find_path(
        no_exits_public_key.into(),
        node1.into(),
        Some(100),
        Some(1000),
        None,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        MAX_PAYMENT_TLC_EXPIRY_LIMIT,
        false,
        &[],
        &Default::default(),
        true,
    );
    assert!(route.is_err());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_node_order() {
    let mut network = MockNetworkGraph::new(6);
    let node1 = network.keys[1];
    let node2 = network.keys[2];
    let node3 = network.keys[3];

    network.add_edge(1, 2, Some(1000), Some(4));
    network.add_edge(2, 3, Some(1000), Some(4));

    let route = network.graph.find_path(
        node1.into(),
        node3.into(),
        Some(100),
        Some(1000),
        None,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        MAX_PAYMENT_TLC_EXPIRY_LIMIT,
        false,
        &[],
        &Default::default(),
        true,
    );
    assert!(route.is_ok());
    // check the order of nodes in router is node1 -> node2 -> node3
    let route = route.unwrap();
    assert_eq!(route.len(), 2);
    assert_eq!(route[0].target, node2.into());
    assert_eq!(route[1].target, node3.into());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_with_expiry_limit() {
    let mut network = MockNetworkGraph::new(6);
    let (node1, node2) = (network.keys[1], network.keys[2]);

    network.add_edge(1, 2, Some(1000), Some(4));

    let route = network.graph.find_path(
        node1.into(),
        node2.into(),
        Some(100),
        Some(1000),
        None,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        MAX_PAYMENT_TLC_EXPIRY_LIMIT,
        false,
        &[],
        &Default::default(),
        true,
    );
    assert!(route.is_ok());

    let route = network.graph.find_path(
        node1.into(),
        node2.into(),
        Some(100),
        Some(1000),
        None,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        100,
        false,
        &[],
        &Default::default(),
        true,
    );
    assert!(route.is_err());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_rejects_random_expiry_over_tlc_limit() {
    let mut network = MockNetworkGraph::new(3);
    network
        .graph
        .set_fixed_rand_expiry_delta(DEFAULT_TLC_EXPIRY_DELTA);

    network.set_source(network.keys[1]);
    network.add_edge(1, 2, Some(10_000), Some(0));
    network.add_edge(2, 3, Some(10_000), Some(0));

    let target = network.keys[3];
    let base_route_expiry = FINAL_TLC_EXPIRY_DELTA_IN_TESTS + TLC_EXPIRY_DELTA_IN_TESTS;
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(target.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(base_route_expiry)
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment data")
            .into();

    assert_tlc_expiry_limit_error(network.graph.build_route(
        payment_state.amount,
        None,
        None,
        &payment_state,
    ));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_allows_random_expiry_within_tlc_limit() {
    let mut network = MockNetworkGraph::new(3);
    network
        .graph
        .set_fixed_rand_expiry_delta(DEFAULT_TLC_EXPIRY_DELTA);

    network.set_source(network.keys[1]);
    network.add_edge(1, 2, Some(10_000), Some(0));
    network.add_edge(2, 3, Some(10_000), Some(0));

    let target = network.keys[3];
    let base_route_expiry = FINAL_TLC_EXPIRY_DELTA_IN_TESTS + TLC_EXPIRY_DELTA_IN_TESTS;
    let tlc_expiry_limit = base_route_expiry + DEFAULT_TLC_EXPIRY_DELTA;
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(target.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(tlc_expiry_limit)
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment data")
            .into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state)
        .expect("route should fit after accounting for random expiry delta");
    let after = now_timestamp_as_millis_u64();

    for hop in &route {
        assert!(
            hop.expiry <= after + tlc_expiry_limit,
            "actual hop expiry {} exceeds limit {}",
            hop.expiry,
            after + tlc_expiry_limit
        );
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_mpp_route_rejects_random_expiry_over_tlc_limit() {
    let mut network = MockNetworkGraph::new(3);
    network
        .graph
        .set_fixed_rand_expiry_delta(DEFAULT_TLC_EXPIRY_DELTA);

    network.set_source(network.keys[1]);
    network.add_edge(1, 2, Some(10_000), Some(0));
    network.add_edge(2, 3, Some(10_000), Some(0));

    let target = network.keys[3];
    let base_route_expiry = FINAL_TLC_EXPIRY_DELTA_IN_TESTS + TLC_EXPIRY_DELTA_IN_TESTS;
    let payment_data = SendPaymentDataBuilder::new(target.into(), 1000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(base_route_expiry)
        .max_fee_amount(Some(1000))
        .max_parts(Some(2))
        .allow_mpp(true)
        .build()
        .expect("valid payment data");
    let payment_state = SendPaymentState::with_channel_stats(
        payment_data,
        GraphChannelStat::new(Some(network.graph.channel_stats())),
    );

    assert_tlc_expiry_limit_error(network.graph.build_route(
        payment_state.amount,
        Some(1),
        None,
        &payment_state,
    ));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_trampoline_route_rejects_random_expiry_over_tlc_limit() {
    let mut network = MockNetworkGraph::new(3);
    network
        .graph
        .set_fixed_rand_expiry_delta(DEFAULT_TLC_EXPIRY_DELTA);

    network.set_source(network.keys[1]);
    let first_trampoline = network.keys[2];
    let target = network.keys[3];
    network.add_edge(1, 2, Some(10_000), Some(0));

    let base_final = FINAL_TLC_EXPIRY_DELTA_IN_TESTS.max(MIN_TLC_EXPIRY_DELTA);
    let segment_budget =
        TRAMPOLINE_FORWARDING_ROUTE_DELTA_COUNT * DEFAULT_TLC_EXPIRY_DELTA + MIN_TLC_EXPIRY_DELTA;
    let tlc_expiry_limit = base_final + segment_budget;
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(target.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(tlc_expiry_limit)
            .max_fee_amount(Some(1000))
            .trampoline_hops(Some(vec![first_trampoline.into()]))
            .build()
            .expect("valid payment data")
            .into();

    assert_tlc_expiry_limit_error(network.graph.build_route(
        payment_state.amount,
        None,
        None,
        &payment_state,
    ));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_explicit_router_rejects_random_expiry_over_tlc_limit() {
    let mut network = MockNetworkGraph::new(1);
    network
        .graph
        .set_fixed_rand_expiry_delta(DEFAULT_TLC_EXPIRY_DELTA);
    network.add_edge(0, 1, Some(10_000), Some(0));

    let target = network.keys[1];
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(target.into(), 1000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .max_fee_amount(Some(0))
            .router(vec![RouterHop {
                target: target.into(),
                channel_outpoint: network.edges[0].2.clone(),
                amount_received: 1000,
                incoming_tlc_expiry: FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            }])
            .build()
            .expect("valid payment data")
            .into();

    assert_tlc_expiry_limit_error(network.graph.build_route(
        payment_state.amount,
        None,
        None,
        &payment_state,
    ));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_three_nodes_amount() {
    let mut network = MockNetworkGraph::new(3);
    network.add_edge(0, 2, Some(500), Some(200000));
    network.add_edge(2, 3, Some(500), Some(20000));
    let node2 = network.keys[2];
    let node3 = network.keys[3];
    // Test build route from node1 to node3
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node3.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route.len(), 3);
    assert_eq!(
        route[0].funding_tx_hash,
        network.edges[0].2.tx_hash().into()
    );
    assert_eq!(
        route[1].funding_tx_hash,
        network.edges[1].2.tx_hash().into()
    );

    assert_eq!(route[0].next_hop, Some(node2.into()));
    assert_eq!(route[1].next_hop, Some(node3.into()));
    assert_eq!(route[2].next_hop, None);

    assert_eq!(route[0].amount, 102);
    assert_eq!(route[1].amount, 100);
    assert_eq!(route[2].amount, 100);
}

// TODO: pass randomized input to this function.
fn do_test_graph_build_route_expiry(n_nodes: usize) {
    let mut network = MockNetworkGraph::new(n_nodes);
    let ns = (0..n_nodes).collect::<Vec<_>>();
    for window in ns.windows(2) {
        let source = window[0];
        let target = window[1];
        network.add_edge(source, target, Some(500000), Some(0));
    }
    let last_node = network.keys[n_nodes - 1];
    let timestamp_before_building_route = now_timestamp_as_millis_u64();
    // Send a payment from the first node to the last node

    network.graph.set_fixed_rand_expiry_delta(0);
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(last_node.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    let timestamp_after_building_route = now_timestamp_as_millis_u64();
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route.len(), n_nodes);
    for i in 0..(n_nodes - 1) {
        assert_eq!(
            route[i].funding_tx_hash,
            network.edges[i].2.tx_hash().into()
        );
        assert_eq!(route[i].next_hop, Some(network.keys[i + 1].into()));
    }

    assert_eq!(route[n_nodes - 1].next_hop, None);
    assert_eq!(route[n_nodes - 1].funding_tx_hash, Default::default());

    for i in 0..n_nodes - 1 {
        assert!(
            route[i].expiry
                <= timestamp_after_building_route
                    + TLC_EXPIRY_DELTA_IN_TESTS * ((n_nodes - i - 2) as u64)
                    + FINAL_TLC_EXPIRY_DELTA_IN_TESTS
        );
        assert!(
            route[i].expiry
                >= timestamp_before_building_route
                    + TLC_EXPIRY_DELTA_IN_TESTS * ((n_nodes - i - 2) as u64)
                    + FINAL_TLC_EXPIRY_DELTA_IN_TESTS
        );
    }
    assert_eq!(route[n_nodes - 1].expiry, route[n_nodes - 2].expiry);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_2_nodes_expiry() {
    do_test_graph_build_route_expiry(2);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_3_nodes_expiry() {
    do_test_graph_build_route_expiry(3);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_4_nodes_expiry() {
    do_test_graph_build_route_expiry(4);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_99_nodes_expiry() {
    do_test_graph_build_route_expiry(99);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_below_min_tlc_value() {
    let mut network = MockNetworkGraph::new(3);
    // Add edges with min_tlc_value set to 50
    network.add_edge_with_config(0, 2, Some(500), Some(2), Some(50), None, None, None);
    network.add_edge_with_config(2, 3, Some(500), Some(2), Some(50), None, None, None);
    let node3 = network.keys[3];

    // Test build route from node1 to node3 with amount below min_tlc_value
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node3.into(), 10, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_err());
}

#[test]
fn test_graph_build_route_select_edge_with_latest_timestamp() {
    let mut network = MockNetworkGraph::new(3);
    // Add edges with min_tlc_value set to 50
    network.add_edge_with_config(0, 2, Some(500), Some(2), Some(50), None, None, None);
    // sleep 100 ms
    std::thread::sleep(crate::time::Duration::from_millis(100));
    network.add_edge_with_config(0, 2, Some(500), Some(2), Some(50), None, None, None);
    let node2 = network.keys[2];

    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node2.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    eprintln!("got route {:?}", route);
    let route = route.unwrap();
    assert_eq!(route.len(), 2);
    // assert we use the second added edge
    assert_eq!(
        route[0].funding_tx_hash,
        network.edges[1].2.tx_hash().into()
    );
}

#[test]
fn test_graph_build_route_select_edge_with_large_capacity() {
    let mut network = MockNetworkGraph::new(3);
    // Add edges with min_tlc_value set to 50
    network.add_edge_with_config(0, 2, Some(501), Some(2), Some(50), None, None, None);
    // sleep 100 ms
    std::thread::sleep(std::time::Duration::from_millis(100));
    network.add_edge_with_config(0, 2, Some(500), Some(2), Some(50), None, None, None);
    let node2 = network.keys[2];

    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node2.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route.len(), 2);
    // assert we use the first edge with large capacity
    assert_eq!(
        route[0].funding_tx_hash,
        network.edges[0].2.tx_hash().into()
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_udt() {
    let mut network = MockNetworkGraph::new(3);
    let udt_type_script = Script::default();
    network.add_edge_udt(1, 2, Some(1000), Some(1), udt_type_script.clone());
    let node2 = network.keys[2];

    let route = network.find_path_udt(1, 2, 100, 1000, udt_type_script.clone());
    assert!(route.is_ok());

    let route = route.unwrap();
    assert_eq!(route.len(), 1);
    assert_eq!(route[0].target, node2.into());
    assert_eq!(route[0].channel_outpoint, network.edges[0].2);

    let route = network.find_path(1, 3, 10, 100);
    assert!(route.is_err());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_mark_failed_channel() {
    let mut network = MockNetworkGraph::new(5);
    network.add_edge(0, 2, Some(500), Some(2));
    network.add_edge(2, 3, Some(500), Some(2));
    let node3 = network.keys[3];

    network.mark_channel_failed(2, 3);
    // Test build route from node1 to node3
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node3.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_err());

    network.add_edge(0, 5, Some(500), Some(2));
    network.add_edge(5, 3, Some(500), Some(2));

    // Test build route from node1 to node3
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node3.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_session_router() {
    let mut network = MockNetworkGraph::new(5);
    network.add_edge(0, 2, Some(500), Some(50000));
    network.add_edge(2, 3, Some(500), Some(20000));
    network.add_edge(3, 4, Some(500), Some(2));

    let node0 = network.keys[0];
    let node2 = network.keys[2];
    let node3 = network.keys[3];
    let node4 = network.keys[4];

    // Test build route from node1 to node4 should be Ok
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node4.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());

    let route = route.unwrap();
    let session_route = SessionRoute::new(node0.into(), node4.into(), &route);
    let fee = session_route.fee();
    // round_up(101 * 2000 / 1000000) = 3, so the total amount = 101 + 3 = 104
    assert_eq!(route[0].amount, 104);
    assert_eq!(route[1].amount, 101);
    assert_eq!(route[2].amount, 100);
    assert_eq!(route[3].amount, 100);
    assert_eq!(fee, 4);
    let session_route_keys: Vec<_> = session_route.nodes.iter().map(|x| x.pubkey).collect();
    assert_eq!(
        session_route_keys,
        vec![node0.into(), node2.into(), node3.into(), node4.into()]
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_explicit_router_rejects_overflowing_expiry() {
    let mut network = MockNetworkGraph::new(2);
    network.add_edge(0, 1, Some(1000), Some(0));

    let node1 = network.keys[1];
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node1.into(), 100, Hash256::default())
            .max_fee_amount(Some(0))
            .router(vec![RouterHop {
                target: node1.into(),
                channel_outpoint: network.edges[0].2.clone(),
                amount_received: 100,
                incoming_tlc_expiry: u64::MAX,
            }])
            .build()
            .expect("valid payment data")
            .into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(matches!(route, Err(PathFindError::Overflow(_))));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_explicit_router_validates_udt() {
    let mut network = MockNetworkGraph::new(2);
    network.add_edge_udt(0, 1, Some(1000), Some(0), Script::default());

    let node1 = network.keys[1];
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node1.into(), 100, Hash256::default())
            .max_fee_amount(Some(0))
            .router(vec![RouterHop {
                target: node1.into(),
                channel_outpoint: network.edges[0].2.clone(),
                amount_received: 100,
                incoming_tlc_expiry: FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            }])
            .build()
            .expect("valid payment data")
            .into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(matches!(route, Err(PathFindError::NoPathFound)));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_path_rejects_amount_overflow() {
    let mut network = MockNetworkGraph::new(3);
    network.add_edge(0, 1, Some(u128::MAX), Some(0));
    network.add_edge(1, 2, Some(u128::MAX), Some(1));

    let result = network.graph.build_path(
        network.keys[0].into(),
        BuildRouterCommand {
            amount: Some(u128::MAX),
            udt_type_script: None,
            hops_info: vec![
                HopRequire {
                    pubkey: network.keys[1].into(),
                    channel_outpoint: Some(network.edges[0].2.clone()),
                },
                HopRequire {
                    pubkey: network.keys[2].into(),
                    channel_outpoint: Some(network.edges[1].2.clone()),
                },
            ],
            final_tlc_expiry_delta: Some(FINAL_TLC_EXPIRY_DELTA_IN_TESTS),
        },
    );

    assert!(matches!(result, Err(PathFindError::Overflow(_))));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_path_rejects_expiry_overflow() {
    let mut network = MockNetworkGraph::new(2);
    network.add_edge(0, 1, Some(1000), Some(0));

    let result = network.graph.build_path(
        network.keys[0].into(),
        BuildRouterCommand {
            amount: Some(100),
            udt_type_script: None,
            hops_info: vec![HopRequire {
                pubkey: network.keys[1].into(),
                channel_outpoint: Some(network.edges[0].2.clone()),
            }],
            final_tlc_expiry_delta: Some(u64::MAX),
        },
    );

    assert!(matches!(result, Err(PathFindError::Overflow(_))));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_mark_failed_node() {
    let mut network = MockNetworkGraph::new(5);
    network.add_edge(0, 2, Some(500), Some(2));
    network.add_edge(2, 3, Some(500), Some(2));
    network.add_edge(2, 4, Some(500), Some(2));

    let node3 = network.keys[3];
    let node4 = network.keys[4];

    // Test build route from node1 to node3
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node3.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());

    // Test build route from node1 to node4 should be Ok
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node4.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());

    network.mark_node_failed(2);

    // Test build route from node1 to node3
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node3.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_err());

    // Test build route from node1 to node4
    let payment_state: SendPaymentState =
        SendPaymentDataBuilder::new(node4.into(), 100, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .timeout(Some(10))
            .max_fee_amount(Some(1000))
            .build()
            .expect("valid payment_data")
            .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_err());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_payment_self_default_is_false() {
    let mut network = MockNetworkGraph::new(5);
    network.add_edge(0, 2, Some(500), Some(2));
    network.add_edge(2, 3, Some(500), Some(2));
    network.add_edge(2, 4, Some(500), Some(2));

    let node0 = network.keys[0];

    // node0 is the source node
    let command = SendPaymentCommand {
        target_pubkey: Some(node0.into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        ..Default::default()
    };
    let payment_data = SendPaymentData::new(command, Currency::Fibd);
    assert!(payment_data.is_ok());

    let payment_state: SendPaymentState = payment_data.unwrap().into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_err());
    let message = route.unwrap_err().to_string();
    assert!(message.contains("allow_self_payment is not enabled, can not pay to self"));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_payment_pay_single_path() {
    let mut network = MockNetworkGraph::new(9);
    network.add_edge(0, 2, Some(500), Some(2));
    network.add_edge(2, 3, Some(500), Some(2));
    network.add_edge(2, 4, Some(500), Some(2));
    network.add_edge(4, 5, Some(500), Some(2));
    network.add_edge(5, 6, Some(500), Some(2));

    // node0 is the source node
    let command = SendPaymentCommand {
        target_pubkey: Some(network.keys[6].into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        allow_self_payment: true,
        ..Default::default()
    };
    let payment_data = SendPaymentData::new(command, Currency::Fibd);
    assert!(payment_data.is_ok());
    let payment_state: SendPaymentState = payment_data.unwrap().into();

    network.add_edge(4, 0, Some(1000), Some(2));
    network.build_route_with_expect(&payment_state, vec![2, 4, 5, 6]);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_payment_pay_self_with_one_node() {
    let mut network = MockNetworkGraph::new(9);
    network.add_edge(0, 2, Some(500), Some(2));
    network.add_edge(2, 0, Some(500), Some(2));

    let node0 = network.keys[0];

    // node0 is the source node
    let command = SendPaymentCommand {
        target_pubkey: Some(network.keys[0].into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        allow_self_payment: true,
        ..Default::default()
    };
    let payment_data = SendPaymentData::new(command, Currency::Fibd);
    assert!(payment_data.is_ok());
    let payment_state: SendPaymentState = payment_data.unwrap().into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route[1].next_hop, Some(node0.into()));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_payment_pay_self_with_one_node_fee_rate() {
    let mut network = MockNetworkGraph::new(9);
    network.add_edge(0, 2, Some(500), Some(2));
    network.add_edge(2, 0, Some(500), Some(200000));

    let node0 = network.keys[0];

    // node0 is the source node
    let command = SendPaymentCommand {
        target_pubkey: Some(network.keys[0].into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        allow_self_payment: true,
        ..Default::default()
    };
    let payment_data = SendPaymentData::new(command, Currency::Fibd);
    assert!(payment_data.is_ok());
    let payment_state: SendPaymentState = payment_data.unwrap().into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route.len(), 3);
    assert_eq!(route[0].amount, 120);
    assert_eq!(route[1].amount, 100);
    assert_eq!(route[2].amount, 100);
    assert_eq!(route[1].next_hop, Some(node0.into()));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_with_double_edge_node() {
    let mut network = MockNetworkGraph::new(3);
    // Add edges with min_tlc_value set to 50
    // A <-> B, A is initiator, and A -> B with fee rate 5000, B -> A with fee rate 600000
    network.add_edge_with_config(
        0,
        2,
        Some(500),
        Some(5000),
        Some(50),
        None,
        Some(600000),
        None,
    );
    // A -> B, B is initiator, B -> A with fee rate 100000, A -> B with fee rate 200
    network.add_edge_with_config(
        2,
        0,
        Some(500),
        Some(100000),
        Some(50),
        None,
        Some(200),
        None,
    );

    // node0 is the source node
    let command = SendPaymentCommand {
        target_pubkey: Some(network.keys[0].into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        allow_self_payment: true,
        ..Default::default()
    };
    let payment_state: SendPaymentState = SendPaymentData::new(command, Currency::Fibd)
        .unwrap()
        .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_with_other_node_maybe_better() {
    let mut network = MockNetworkGraph::new(3);
    // Add edges with min_tlc_value set to 50
    // A <-> B, A is initiator, and A -> B with fee rate 5000, B -> A with fee rate 600000
    network.add_edge_with_config(
        0,
        2,
        Some(500),
        Some(600000),
        Some(50),
        None,
        Some(600000),
        None,
    );
    // A -> B, B is initiator, B -> A with fee rate 100000, A -> B with fee rate 200
    network.add_edge_with_config(
        2,
        0,
        Some(500),
        Some(100000),
        Some(50),
        None,
        Some(600000),
        None,
    );
    // B <-> C, B is initiator
    network.add_edge_with_config(2, 3, Some(500), Some(2), Some(50), None, Some(1), None);

    let node0 = network.keys[0];
    let node1 = network.keys[2];

    // node0 is the source node
    let command = SendPaymentCommand {
        target_pubkey: Some(network.keys[0].into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        allow_self_payment: true,
        ..Default::default()
    };
    let payment_state: SendPaymentState = SendPaymentData::new(command, Currency::Fibd)
        .unwrap()
        .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route[0].next_hop, Some(node1.into()));
    assert_eq!(route[1].next_hop, Some(node0.into()));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_payment_pay_self_will_ok() {
    let mut network = MockNetworkGraph::new(9);
    network.add_edge(0, 2, Some(500), Some(2));
    network.add_edge(2, 3, Some(500), Some(2));
    network.add_edge(2, 4, Some(500), Some(2));
    network.add_edge(4, 5, Some(500), Some(2));
    network.add_edge(5, 6, Some(500), Some(2));

    // node0 is the source node
    let command = SendPaymentCommand {
        target_pubkey: Some(network.keys[0].into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        allow_self_payment: true,
        ..Default::default()
    };
    let payment_data = SendPaymentData::new(command, Currency::Fibd);
    assert!(payment_data.is_ok());
    let payment_state: SendPaymentState = payment_data.unwrap().into();

    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    // since we don't have a route to node0, it will fail
    assert!(route.is_err());

    // add a long path
    let mut possible_expects = vec![];
    network.add_edge(6, 0, Some(500), Some(2));
    possible_expects.push(vec![2, 4, 5, 6, 0]);
    network.build_route_with_possible_expects(&payment_state, &possible_expects);

    // now add another shorter path
    network.add_edge(4, 0, Some(1000), Some(2));
    possible_expects.push(vec![2, 4, 0]);
    network.build_route_with_possible_expects(&payment_state, &possible_expects);

    // now add another shorter path
    network.add_edge(2, 0, Some(1000), Some(2));
    possible_expects.push(vec![2, 0]);
    network.build_route_with_possible_expects(&payment_state, &possible_expects);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_with_path_limits() {
    let mut network = MockNetworkGraph::new(100);
    // Add edges with min_tlc_value set to 50
    let mut fee_rate = 100000;
    for i in 0..99 {
        fee_rate -= 1000;
        network.add_edge_with_config(
            i,
            i + 1,
            Some(5000000),
            Some(fee_rate),
            Some(50),
            None,
            Some(100),
            None,
        );
    }

    let node99 = network.keys[99];

    // node0 is the source node
    let command = SendPaymentCommand {
        target_pubkey: Some(node99.into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(10000000),
        keysend: Some(false),
        allow_self_payment: true,
        ..Default::default()
    };
    let payment_state: SendPaymentState = SendPaymentData::new(command, Currency::Fibd)
        .unwrap()
        .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    assert_eq!(route.len(), 100);
    assert_eq!(route[98].next_hop, Some(node99.into()));

    // make sure the fee is decreasing
    let mut fees = vec![];
    for i in 0..98 {
        fees.push(route[i].amount - route[i + 1].amount);
    }
    assert!(fees.windows(2).all(|x| x[0] >= x[1]));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_build_route_with_path_limit_fail_with_fee_not_enough() {
    let mut network = MockNetworkGraph::new(100);
    // Add edges with min_tlc_value set to 50
    for i in 0..99 {
        network.add_edge_with_config(
            i,
            i + 1,
            Some(100), // the capacity can not provide the fee with long path
            Some(500),
            Some(50),
            None,
            Some(100),
            None,
        );
    }

    let node99 = network.keys[99];

    // node0 is the source node
    let command = SendPaymentCommand {
        target_pubkey: Some(node99.into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        allow_self_payment: true,
        ..Default::default()
    };
    let payment_state: SendPaymentState = SendPaymentData::new(command, Currency::Fibd)
        .unwrap()
        .into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_err());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_payment_expiry_is_in_right_order() {
    let mut network = MockNetworkGraph::new(5);
    network.add_edge(0, 1, Some(500), Some(2));
    network.add_edge(1, 2, Some(500), Some(2));
    network.add_edge(2, 3, Some(500), Some(2));

    let node3 = network.keys[3];

    let command = SendPaymentCommand {
        target_pubkey: Some(node3.into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        ..Default::default()
    };
    let payment_data = SendPaymentData::new(command, Currency::Fibd);
    assert!(payment_data.is_ok());

    let current_time = now_timestamp_as_millis_u64();
    let payment_state: SendPaymentState = payment_data.unwrap().into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    let expiries = route.iter().map(|e| e.expiry).collect::<Vec<_>>();
    assert_eq!(expiries.len(), 4);
    assert_eq!(expiries[0] - expiries[1], TLC_EXPIRY_DELTA_IN_TESTS);
    assert_eq!(expiries[1] - expiries[2], TLC_EXPIRY_DELTA_IN_TESTS);
    assert_eq!(expiries[2], expiries[3]);
    assert!(expiries[3] >= current_time + FINAL_TLC_EXPIRY_DELTA_IN_TESTS);

    let final_tlc_expiry_delta = 987654;
    let command = SendPaymentCommand {
        target_pubkey: Some(node3.into()),
        amount: Some(100),
        payment_hash: Some(Hash256::default()),
        final_tlc_expiry_delta: Some(final_tlc_expiry_delta),
        timeout: Some(10),
        max_fee_amount: Some(1000),
        keysend: Some(false),
        ..Default::default()
    };
    let payment_data = SendPaymentData::new(command, Currency::Fibd);
    assert!(payment_data.is_ok());

    let current_time = now_timestamp_as_millis_u64();
    let payment_state: SendPaymentState = payment_data.unwrap().into();
    let route = network
        .graph
        .build_route(payment_state.amount, None, None, &payment_state);
    assert!(route.is_ok());
    let route = route.unwrap();
    let expiries = route.iter().map(|e| e.expiry).collect::<Vec<_>>();
    assert_eq!(expiries.len(), 4);
    assert!(expiries[3] >= current_time + final_tlc_expiry_delta);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_source_with_multiple_edges_fee_rate() {
    init_tracing();

    let mut network = MockNetworkGraph::new(6);
    let node1 = network.keys[1];
    let node3 = network.keys[3];

    network.add_edge(1, 2, Some(1000), Some(1000));
    network.add_edge(1, 2, Some(1001), Some(1000));
    network.add_edge(1, 2, Some(1002), Some(1000000));
    network.add_edge(2, 3, Some(1000), Some(1000));

    let route = network
        .graph
        .find_path(
            node1.into(),
            node3.into(),
            Some(100),
            Some(1000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            true,
        )
        .unwrap();

    eprintln!("router: {:?}", route);
    // source node will not charge fee, even the edges[2] fee rate is high
    assert_eq!(route[0].channel_outpoint, network.edges[2].2);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_source_with_multiple_edges_with_different_fee_rate() {
    init_tracing();

    let mut network = MockNetworkGraph::new(6);
    let node1 = network.keys[1];
    let node3 = network.keys[3];

    network.add_edge_with_config(1, 2, Some(1000), Some(1000), None, None, None, Some(1000));
    network.add_edge_with_config(1, 2, Some(1001), Some(1000), None, None, None, Some(1000));
    network.add_edge_with_config(
        1,
        2,
        Some(1002),
        Some(1005), // high fee rate
        None,
        None,
        None,
        Some(1000),
    );
    network.add_edge(2, 3, Some(1000), Some(1000));

    let route = network
        .graph
        .find_path(
            node1.into(),
            node3.into(),
            Some(100),
            Some(1000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            true,
        )
        .unwrap();

    eprintln!("router: {:?}", route);
    // source node will not charge fee, even the edges[2] fee rate is high
    assert_eq!(route[0].channel_outpoint, network.edges[2].2);
}

#[test]
fn test_graph_find_path_source_with_multiple_edges_with_invalid_tlc_delta() {
    init_tracing();

    let mut network = MockNetworkGraph::new(6);
    let node1 = network.keys[1];
    let node3 = network.keys[3];

    network.add_edge_with_config(1, 2, Some(1000), Some(1000), None, None, None, Some(1000));
    network.add_edge_with_config(1, 2, Some(1001), Some(1000), None, None, None, Some(1000));
    network.add_edge_with_config(
        1,
        2,
        Some(1002),
        Some(1000),
        None,
        None,
        None,
        Some(10000000000), // invalid tlc expiry delta,
                           // should not be used in path finding
    );
    network.add_edge(2, 3, Some(1000), Some(1000));

    let route = network
        .graph
        .find_path(
            node1.into(),
            node3.into(),
            Some(100),
            Some(1000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            true,
        )
        .unwrap();

    eprintln!("router: {:?}", route);
    // we will not consider the edge with invalid tlc expiry delta
    assert_eq!(route[0].channel_outpoint, network.edges[1].2);
}

#[test]
fn test_graph_find_path_will_consider_tlc_expiry_delta() {
    init_tracing();

    let mut network = MockNetworkGraph::new(6);
    let node1 = network.keys[1];
    let node3 = network.keys[3];

    network.add_edge_with_config(1, 2, Some(100100), Some(1000), None, None, None, Some(1000));
    network.add_edge_with_config(2, 3, Some(100200), Some(1000), None, None, None, Some(1000));
    network.add_edge_with_config(
        2,
        3,
        Some(100500), // most large amount
        Some(1000),
        None,
        None,
        None,
        Some(1000000000), // large tlc expiry delta
    );
    network.add_edge_with_config(
        2,
        3,
        Some(100200),
        Some(1000),
        None,
        None,
        None,
        Some(100000), // second large tlc expiry delta
    );

    let route = network
        .graph
        .find_path(
            node1.into(),
            node3.into(),
            Some(100000),
            Some(1000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            true,
        )
        .unwrap();

    eprintln!("router: {:?}", route);
    // source node will not charge fee, even the edges[2] fee rate is high
    assert_eq!(route[1].channel_outpoint, network.edges[1].2);
}

#[test]
fn test_graph_find_path_max_capacity() {
    init_tracing();

    let mut network = MockNetworkGraph::new(6);
    let node1 = network.keys[1];
    let node4 = network.keys[4];

    // Path 1: 1 -> 2 -> 4, capacity 100
    network.add_edge(1, 2, Some(100), Some(0));
    network.add_edge(2, 4, Some(100), Some(0));

    // Path 2: 1 -> 3 -> 4, capacity 500
    network.add_edge(1, 3, Some(500), Some(0));
    network.add_edge(3, 4, Some(500), Some(0));

    let route = network
        .graph
        .find_path(
            node1.into(),
            node4.into(),
            None, // Find max capacity path
            None,
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            true,
        )
        .unwrap();

    eprintln!("router: {:?}", route);
    assert_eq!(route.len(), 2);
    // Should choose path via node 3 (index 1 in route, since route is reversed? No, route is source to target)
    // Route[0] is 1->3, Route[1] is 3->4.
    // We expect edges[2] and edges[3]
    assert_eq!(route[0].channel_outpoint, network.edges[2].2);
    assert_eq!(route[1].channel_outpoint, network.edges[3].2);

    // Check amount_received (capacity)
    // The bottleneck capacity is 500.
    assert_eq!(route[0].amount_received, 500);
    assert_eq!(route[1].amount_received, 500);
}

#[test]
fn test_graph_find_path_max_capacity_with_fee_rate() {
    init_tracing();

    let mut network = MockNetworkGraph::new(6);
    let node1 = network.keys[1];
    let node4 = network.keys[4];

    // Path 1: 1 -> 2 -> 4, capacity 100
    network.add_edge(1, 2, Some(100), Some(10));
    network.add_edge(2, 4, Some(100), Some(10));

    // Path 2: 1 -> 3 -> 4, capacity 500
    network.add_edge(1, 3, Some(500), Some(10));
    network.add_edge(3, 4, Some(500), Some(10));

    let route = network
        .graph
        .find_path(
            node1.into(),
            node4.into(),
            None, // Find max capacity path
            None,
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            true,
        )
        .unwrap();

    eprintln!("router: {:?}", route);
    assert_eq!(route.len(), 2);
    // Should choose path via node 3 (index 1 in route, since route is reversed? No, route is source to target)
    // Route[0] is 1->3, Route[1] is 3->4.
    // We expect edges[2] and edges[3]
    assert_eq!(route[0].channel_outpoint, network.edges[2].2);
    assert_eq!(route[1].channel_outpoint, network.edges[3].2);

    // Check amount_received (capacity)
    // Now we don't consider fee rate for max_capacity_search
    assert_eq!(route[0].amount_received, 500);
    assert_eq!(route[1].amount_received, 500);
}

#[test]
fn test_graph_find_path_rejects_hop_hint_expiry_delta_overflow() {
    init_tracing();

    let network = MockNetworkGraph::new(3);
    let node1 = network.keys[1];
    let node2 = network.keys[2];
    let node3 = network.keys[3];
    let hinted_channel = OutPoint::from_slice(&[42; 36]).unwrap();
    let hop_hints = vec![HopHint {
        pubkey: node2.into(),
        channel_outpoint: hinted_channel,
        fee_rate: 0,
        tlc_expiry_delta: u64::MAX,
    }];

    let route = network.graph.find_path(
        node1.into(),
        node3.into(),
        Some(100),
        Some(1000),
        None,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        MAX_PAYMENT_TLC_EXPIRY_LIMIT,
        false,
        &hop_hints,
        &Default::default(),
        true,
    );

    eprintln!("debug router: {:?}", route);
    assert!(matches!(route, Err(PathFindError::Overflow(_))));
}

#[test]
fn test_graph_channels_filters_oversized_fee_rate_consistently_with_memory_graph() {
    let (store, _dir) = generate_store();
    let keys = generate_key_pairs(3);
    let (source_pk, node1_pk, node2_pk) = (
        Pubkey::from(keys[0].1),
        Pubkey::from(keys[1].1),
        Pubkey::from(keys[2].1),
    );
    let outpoint = OutPoint::from_slice(&[7u8; 36]).unwrap();
    let xonly = XOnlyPublicKey::from(keys[1].1);

    let ca = ChannelAnnouncement::new_unsigned(
        &node1_pk,
        &node2_pk,
        outpoint.clone(),
        get_chain_hash(),
        &xonly,
        1_000,
        None,
    );
    store.save_channel_announcement(1_000, ca);

    // Pre-upgrade store fixture: node1 has fee > u64::MAX (would truncate to 42 with `as u64`),
    // while node2 is at the exact u64::MAX boundary and should remain accepted.
    let oversized_update = new_channel_update_unsigned(
        outpoint.clone(),
        2_000,
        ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
        ChannelUpdateChannelFlags::empty(),
        DEFAULT_TLC_EXPIRY_DELTA,
        0,
        (1u128 << 64) + 42,
    );
    store.save_channel_update(oversized_update);

    let boundary_update = new_channel_update_unsigned(
        outpoint.clone(),
        2_001,
        ChannelUpdateMessageFlags::UPDATE_OF_NODE2,
        ChannelUpdateChannelFlags::empty(),
        DEFAULT_TLC_EXPIRY_DELTA,
        0,
        u64::MAX as u128,
    );
    store.save_channel_update(boundary_update);

    let graph = NetworkGraph::new(store, source_pk, true);
    let in_memory = graph.get_channel(&outpoint).expect("channel in memory");
    let rpc_channels = graph.get_channels_with_params(10, None);
    assert_eq!(rpc_channels.len(), 1);
    let from_rpc = &rpc_channels[0];

    assert_eq!(in_memory.update_of_node1, None);
    assert_eq!(from_rpc.update_of_node1, None);
    assert_eq!(
        in_memory.update_of_node2.map(|u| u.fee_rate),
        Some(u64::MAX)
    );
    assert_eq!(from_rpc.update_of_node2.map(|u| u.fee_rate), Some(u64::MAX));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_high_pending_count_does_not_prune_single_channel() {
    let mut network = MockNetworkGraph::new(3);
    network.add_edge(1, 2, Some(100_000_000_000), Some(1));
    network.add_edge(2, 3, Some(100_000_000_000), Some(1));
    let node1: Pubkey = network.keys[1].into();
    let node2: Pubkey = network.keys[2].into();
    let node3: Pubkey = network.keys[3].into();
    let channel_12 = network.edges[0].2.clone();
    let channel_23 = network.edges[1].2.clone();

    let send_node_12 = if node1 < node2 {
        SentNode::Node1
    } else {
        SentNode::Node2
    };
    let send_node_23 = if node2 < node3 {
        SentNode::Node1
    } else {
        SentNode::Node2
    };

    // 90 pending attempts used to drop 0.95^90 (~0.00989) below DEFAULT_MIN_PROBABILITY (0.01).
    // 124 tests up to MAX_TLC_NUMBER_IN_FLIGHT (125), and 1000 exercises cumulative pending count
    // 2000 on the 2-hop branch (which would overflow u128 distance penalty without the exponent cap).
    for pending in [90usize, 124, 1000] {
        let mut stats = GraphChannelStat::default();
        for _ in 0..pending {
            stats.add_channel(&channel_12, send_node_12, 1);
            stats.add_channel(&channel_23, send_node_23, 1);
        }

        let direct_route = network
            .graph
            .find_path(
                node1,
                node2,
                Some(100_000_000),
                Some(10_000),
                None,
                FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
                MAX_PAYMENT_TLC_EXPIRY_LIMIT,
                false,
                &[],
                &stats,
                false,
            )
            .expect("direct channel should not be pruned solely by pending_count");
        assert_eq!(direct_route.len(), 1);
        assert_eq!(direct_route[0].channel_outpoint, channel_12);

        let multihop_route = network
            .graph
            .find_path(
                node1,
                node3,
                Some(100_000_000),
                Some(10_000),
                None,
                FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
                MAX_PAYMENT_TLC_EXPIRY_LIMIT,
                false,
                &[],
                &stats,
                false,
            )
            .expect("multi-hop channel should not be pruned solely by pending_count");
        assert_eq!(multihop_route.len(), 2);
        assert_eq!(multihop_route[0].channel_outpoint, channel_12);
        assert_eq!(multihop_route[1].channel_outpoint, channel_23);
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_pending_count_still_prefers_less_busy_channel() {
    let mut network = MockNetworkGraph::new(2);
    network.add_edge(1, 2, Some(100_000_000_000), Some(1));
    network.add_edge(1, 2, Some(100_000_000_000), Some(1));
    let node1: Pubkey = network.keys[1].into();
    let node2: Pubkey = network.keys[2].into();
    let channel_0 = network.edges[0].2.clone();
    let channel_1 = network.edges[1].2.clone();
    let send_node = if node1 < node2 {
        SentNode::Node1
    } else {
        SentNode::Node2
    };

    // Check both edge orders for (94 vs 95) and (124 vs 125) to rule out outpoint-order bias.
    for (count_0, count_1, expected) in [
        (95usize, 94usize, &channel_1),
        (94, 95, &channel_0),
        (125, 124, &channel_1),
        (124, 125, &channel_0),
    ] {
        let mut stats = GraphChannelStat::default();
        for _ in 0..count_0 {
            stats.add_channel(&channel_0, send_node, 1);
        }
        for _ in 0..count_1 {
            stats.add_channel(&channel_1, send_node, 1);
        }

        let route = network
            .graph
            .find_path(
                node1,
                node2,
                Some(100_000_000),
                Some(10_000),
                None,
                FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
                MAX_PAYMENT_TLC_EXPIRY_LIMIT,
                false,
                &[],
                &stats,
                false,
            )
            .expect("parallel busy channels should still be routable");
        assert_eq!(route.len(), 1);
        assert_eq!(
            &route[0].channel_outpoint, expected,
            "expected less busy channel for counts ({count_0}, {count_1})"
        );
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_find_path_legacy_multihop_compounding_boundaries() {
    // Previously, pending_count decay compounded across hops inside NodeHeapElement.probability:
    // - 2 hops with 30 pending each yielded 0.95^(30 + 60) = 0.95^90 < 0.01
    // - 3 hops with 15 pending each yielded 0.95^(15 + 30 + 45) = 0.95^90 < 0.01
    let mut network = MockNetworkGraph::new(4);
    network.add_edge(1, 2, Some(100_000_000_000), Some(1));
    network.add_edge(2, 3, Some(100_000_000_000), Some(1));
    network.add_edge(3, 4, Some(100_000_000_000), Some(1));
    let node1: Pubkey = network.keys[1].into();
    let node2: Pubkey = network.keys[2].into();
    let node3: Pubkey = network.keys[3].into();
    let node4: Pubkey = network.keys[4].into();
    let ch12 = network.edges[0].2.clone();
    let ch23 = network.edges[1].2.clone();
    let ch34 = network.edges[2].2.clone();
    let dir = |a: Pubkey, b: Pubkey| {
        if a < b {
            SentNode::Node1
        } else {
            SentNode::Node2
        }
    };

    let mut two_hop_stats = GraphChannelStat::default();
    for _ in 0..30 {
        two_hop_stats.add_channel(&ch12, dir(node1, node2), 1);
        two_hop_stats.add_channel(&ch23, dir(node2, node3), 1);
    }
    let two_hop = network
        .graph
        .find_path(
            node1,
            node3,
            Some(100_000_000),
            Some(10_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &two_hop_stats,
            false,
        )
        .expect("2-hop route with 30 pending per hop should not be pruned");
    assert_eq!(two_hop.len(), 2);

    let mut three_hop_stats = GraphChannelStat::default();
    for _ in 0..15 {
        three_hop_stats.add_channel(&ch12, dir(node1, node2), 1);
        three_hop_stats.add_channel(&ch23, dir(node2, node3), 1);
        three_hop_stats.add_channel(&ch34, dir(node3, node4), 1);
    }
    let three_hop = network
        .graph
        .find_path(
            node1,
            node4,
            Some(100_000_000),
            Some(10_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &three_hop_stats,
            false,
        )
        .expect("3-hop route with 15 pending per hop should not be pruned");
    assert_eq!(three_hop.len(), 3);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_eval_and_update_probability_threshold_and_low_history_with_high_pending() {
    let mut network = MockNetworkGraph::new(2);
    let capacity = 100_000_000_000u128;
    network.add_edge(1, 2, Some(capacity), Some(1));
    let node1: Pubkey = network.keys[1].into();
    let node2: Pubkey = network.keys[2].into();
    let channel = network.edges[0].2.clone();
    let stats = GraphChannelStat::default();

    // Below DEFAULT_MIN_PROBABILITY (0.01): pruned even with 0 pending attempts.
    let mut distances: HashMap<Pubkey, NodeHeapElement> = HashMap::new();
    let mut heap = NodeHeap::new(2);
    network.graph.eval_and_update(
        &channel,
        capacity,
        0,
        node1,
        node2,
        1_000,
        0,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        0,
        0.009_999,
        0,
        0,
        &mut distances,
        &mut heap,
        &stats,
    );
    assert!(distances.is_empty());

    // Exactly at DEFAULT_MIN_PROBABILITY (0.01): kept even with high pending_count,
    // and stored NodeHeapElement.probability stays un-decayed at 0.01.
    let mut distances: HashMap<Pubkey, NodeHeapElement> = HashMap::new();
    let mut heap = NodeHeap::new(2);
    network.graph.eval_and_update(
        &channel,
        capacity,
        0,
        node1,
        node2,
        1_000,
        0,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        0,
        0.01,
        0,
        124,
        &mut distances,
        &mut heap,
        &stats,
    );
    let kept = distances
        .get(&node1)
        .expect("0.01 probability should not be pruned");
    assert_eq!(kept.probability, 0.01);
    assert_eq!(kept.pending_count, 124);

    // End-to-end find_path check: low (but >= 0.01) history probability combined with
    // high pending_count remains routable.
    let (direction, _) = output_direction(node1, node2);
    let now = now_timestamp_as_millis_u64();
    network
        .graph
        .history
        .apply_pair_result(channel.clone(), direction, 500_000_000, false, now);
    let hist_prob =
        network
            .graph
            .history
            .eval_probability(node1, node2, &channel, 250_000_000, capacity);
    assert!(
        (0.01..1.0).contains(&hist_prob),
        "expected history probability in [0.01, 1.0), got {hist_prob}"
    );
    let send_node = if node1 < node2 {
        SentNode::Node1
    } else {
        SentNode::Node2
    };
    let mut busy_stats = GraphChannelStat::default();
    for _ in 0..124 {
        busy_stats.add_channel(&channel, send_node, 1);
    }
    let route = network
        .graph
        .find_path(
            node1,
            node2,
            Some(250_000_000),
            Some(10_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &busy_stats,
            false,
        )
        .expect("low history probability >= 0.01 with high pending_count should remain routable");
    assert_eq!(route.len(), 1);
    assert_eq!(route[0].channel_outpoint, channel);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_eval_and_update_pending_count_exponent_cap_boundary() {
    let mut network = MockNetworkGraph::new(2);
    let capacity = 100_000_000_000u128;
    network.add_edge(1, 2, Some(capacity), Some(1));
    let node1: Pubkey = network.keys[1].into();
    let node2: Pubkey = network.keys[2].into();
    let channel = network.edges[0].2.clone();
    let stats = GraphChannelStat::default();

    let eval_distance = |pending: usize| {
        let mut distances: HashMap<Pubkey, NodeHeapElement> = HashMap::new();
        let mut heap = NodeHeap::new(2);
        network.graph.eval_and_update(
            &channel,
            capacity,
            0,
            node1,
            node2,
            1_000,
            0,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            0,
            1.0,
            0,
            pending,
            &mut distances,
            &mut heap,
            &stats,
        );
        distances
            .get(&node1)
            .expect("edge should be evaluated without overflow")
            .distance
    };

    let d499 = eval_distance(499);
    let d500 = eval_distance(500);
    let d501 = eval_distance(501);
    let d1000 = eval_distance(1000);
    assert!(
        d499 < d500,
        "499 ({d499}) must remain strictly cheaper than 500 ({d500})"
    );
    assert_eq!(d500, d501, "exponent cap must plateau at 500");
    assert_eq!(d500, d1000, "exponent cap must plateau at 500");

    // On the plateau (500 vs 501), an equal-distance second edge does not replace the first.
    let mut distances: HashMap<Pubkey, NodeHeapElement> = HashMap::new();
    let mut heap = NodeHeap::new(2);
    let channel_other = OutPoint::from_slice(&[9u8; 36]).unwrap();
    network.graph.eval_and_update(
        &channel,
        capacity,
        0,
        node1,
        node2,
        1_000,
        0,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        0,
        1.0,
        0,
        500,
        &mut distances,
        &mut heap,
        &stats,
    );
    network.graph.eval_and_update(
        &channel_other,
        capacity,
        0,
        node1,
        node2,
        1_000,
        0,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        0,
        1.0,
        0,
        501,
        &mut distances,
        &mut heap,
        &stats,
    );
    assert_eq!(
        distances
            .get(&node1)
            .unwrap()
            .next_hop
            .as_ref()
            .unwrap()
            .channel_outpoint,
        channel
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_eval_and_update_distance_and_pending_count_overflow_boundaries() {
    let mut network = MockNetworkGraph::new(2);
    let capacity = 100_000_000_000u128;
    network.add_edge(1, 2, Some(capacity), Some(1));
    let node1: Pubkey = network.keys[1].into();
    let node2: Pubkey = network.keys[2].into();
    let channel = network.edges[0].2.clone();
    let empty_stats = GraphChannelStat::default();

    // 1. weight + distance_penalty boundary: exact u128::MAX succeeds, +1 overflows and is skipped.
    let penalty = network
        .graph
        .calculate_distance_based_probability(1.0, 0)
        .expect("base distance penalty");
    let max_valid_weight = u128::MAX - penalty;

    let mut distances: HashMap<Pubkey, NodeHeapElement> = HashMap::new();
    let mut heap = NodeHeap::new(2);
    network.graph.eval_and_update(
        &channel,
        capacity,
        0,
        node1,
        node2,
        1_000,
        0,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        0,
        1.0,
        max_valid_weight,
        0,
        &mut distances,
        &mut heap,
        &empty_stats,
    );
    assert_eq!(distances.get(&node1).unwrap().distance, u128::MAX);

    let mut overflow_distances: HashMap<Pubkey, NodeHeapElement> = HashMap::new();
    let mut overflow_heap = NodeHeap::new(2);
    network.graph.eval_and_update(
        &channel,
        capacity,
        0,
        node1,
        node2,
        1_000,
        0,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        0,
        1.0,
        max_valid_weight + 1,
        0,
        &mut overflow_distances,
        &mut overflow_heap,
        &empty_stats,
    );
    assert!(overflow_distances.is_empty());

    // 2. pending_count checked_add boundary: usize::MAX succeeds (capped at 500), +1 overflows.
    let mut one_pending = GraphChannelStat::default();
    one_pending.add_channel(&channel, SentNode::Node1, 1);

    let mut max_pending_distances: HashMap<Pubkey, NodeHeapElement> = HashMap::new();
    let mut max_pending_heap = NodeHeap::new(2);
    network.graph.eval_and_update(
        &channel,
        capacity,
        0,
        node1,
        node2,
        1_000,
        0,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        0,
        1.0,
        0,
        usize::MAX - 1,
        &mut max_pending_distances,
        &mut max_pending_heap,
        &one_pending,
    );
    assert_eq!(
        max_pending_distances.get(&node1).unwrap().pending_count,
        usize::MAX
    );

    let mut overflow_pending_distances: HashMap<Pubkey, NodeHeapElement> = HashMap::new();
    let mut overflow_pending_heap = NodeHeap::new(2);
    network.graph.eval_and_update(
        &channel,
        capacity,
        0,
        node1,
        node2,
        1_000,
        0,
        FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
        0,
        1.0,
        0,
        usize::MAX,
        &mut overflow_pending_distances,
        &mut overflow_pending_heap,
        &one_pending,
    );
    assert!(overflow_pending_distances.is_empty());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_channel_stat_aggregates_bidirectional_pending_count() {
    let mut network = MockNetworkGraph::new(2);
    network.add_edge(1, 2, Some(100_000_000_000), Some(1));
    let node1: Pubkey = network.keys[1].into();
    let node2: Pubkey = network.keys[2].into();
    let channel = network.edges[0].2.clone();

    let mut stats = GraphChannelStat::default();
    for _ in 0..45 {
        stats.add_channel(&channel, SentNode::Node1, 10);
        stats.add_channel(&channel, SentNode::Node2, 20);
    }

    assert_eq!(stats.get_channel_count(&channel), 90);
    assert_eq!(
        stats.get_channel_sent_amount(&channel, SentNode::Node1),
        450
    );
    assert_eq!(
        stats.get_channel_sent_amount(&channel, SentNode::Node2),
        900
    );

    // 45 + 45 = 90 bidirectional pending attempts still must not prune the channel.
    let route = network
        .graph
        .find_path(
            node1,
            node2,
            Some(100_000_000),
            Some(10_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &stats,
            false,
        )
        .expect("channel with 90 bidirectional pending attempts should remain routable");
    assert_eq!(route.len(), 1);
    assert_eq!(route[0].channel_outpoint, channel);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_select_auto_trampoline_hop_picks_highest_liquidity_allowed_trampoline_peer() {
    init_tracing();

    let mut network = MockNetworkGraph::new(6);
    let source = network.keys[1];
    network.set_source(source);
    let hub_small = network.keys[2];
    let hub_large = network.keys[3];
    let hub_no_trampoline = network.keys[4];
    let hub_untrusted = network.keys[5];
    let seller = network.keys[6];

    network.add_edge(1, 2, Some(2_000), Some(0));
    network.add_edge(1, 3, Some(5_000), Some(0));
    network.add_edge(1, 4, Some(9_000), Some(0));
    // Highest liquidity overall, but NOT in allowed_trampoline_nodes.
    network.add_edge(1, 5, Some(50_000), Some(0));

    let payment = SendPaymentDataBuilder::new(seller.into(), 1_000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(100))
        .build()
        .expect("valid payment");

    // Empty allowlist must fail closed.
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&payment, &[], |_| true),
        None
    );

    let allowed = [hub_small.into(), hub_large.into(), hub_no_trampoline.into()];
    let selected = network
        .graph
        .select_auto_trampoline_hop(&payment, &allowed, |peer| *peer != hub_no_trampoline.into());
    assert_eq!(
        selected,
        Some(hub_large.into()),
        "must pick highest-liquidity allowed trampoline peer, ignoring untrusted {hub_untrusted:?}"
    );

    // Excluding hub_large should fall back to hub_small.
    let selected_small = network
        .graph
        .select_auto_trampoline_hop(&payment, &allowed, |peer| {
            *peer != hub_no_trampoline.into() && *peer != hub_large.into()
        });
    assert_eq!(selected_small, Some(hub_small.into()));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_select_auto_trampoline_hop_skips_when_local_route_exists() {
    init_tracing();

    let mut network = MockNetworkGraph::new(3);
    let source = network.keys[1];
    network.set_source(source);
    let target = network.keys[2];
    let hub = network.keys[3];

    // Direct channel to target plus another peer.
    network.add_edge(1, 2, Some(5_000), Some(0));
    network.add_edge(1, 3, Some(10_000), Some(0));

    let payment = SendPaymentDataBuilder::new(target.into(), 1_000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(100))
        .build()
        .expect("valid payment");

    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&payment, &[hub.into()], |_| true),
        None,
        "direct reachable target must not trigger auto-trampoline"
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_select_auto_trampoline_hop_respects_asset_liquidity_budget_and_guards() {
    init_tracing();

    let mut network = MockNetworkGraph::new(3);
    let source = network.keys[1];
    network.set_source(source);
    let hub = network.keys[2];
    let seller = network.keys[3];
    let allowed = [hub.into()];

    // Source only has a 1_050 CKB channel to hub (node 2).
    network.add_edge(1, 2, Some(1_050), Some(0));

    // Insufficient for amount + max_fee_amount (1_000 + 100 = 1_100 > 1_050).
    let insufficient = SendPaymentDataBuilder::new(seller.into(), 1_000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(100))
        .build()
        .expect("valid payment");
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&insufficient, &allowed, |_| true),
        None
    );

    // Zero fee budget cannot satisfy trampoline fee requirements -> do not switch to trampoline.
    let zero_fee = SendPaymentDataBuilder::new(seller.into(), 500, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(0))
        .build()
        .expect("valid zero-fee payment");
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&zero_fee, &allowed, |_| true),
        None
    );

    // Positive fee budget below `low_total_trampoline_fee` (for amount=1_001, minimal fee=2,
    // while max_fee_amount=1 has `1 / 1 != 0` and `1_002 <= 1_050`) must also return None.
    let below_min_trampoline_fee =
        SendPaymentDataBuilder::new(seller.into(), 1_001, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(1))
            .build()
            .expect("valid low-fee payment");
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&below_min_trampoline_fee, &allowed, |_| true),
        None
    );

    // Mismatched UDT script.
    let udt_payment = SendPaymentDataBuilder::new(seller.into(), 500, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(50))
        .udt_type_script(Some(Script::default()))
        .build()
        .expect("valid udt payment");
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&udt_payment, &allowed, |_| true),
        None
    );

    // Explicit hop_hints disables auto-trampoline.
    let with_hint = SendPaymentDataBuilder::new(seller.into(), 500, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(50))
        .hop_hints(vec![HopHint {
            pubkey: hub.into(),
            channel_outpoint: OutPoint::default(),
            fee_rate: 0,
            tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
        }])
        .build()
        .expect("valid hop_hint payment");
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&with_hint, &allowed, |_| true),
        None
    );

    // Self-payment disables auto-trampoline.
    let self_pay = SendPaymentDataBuilder::new(source.into(), 500, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(50))
        .allow_self_payment(true)
        .build()
        .expect("valid self payment");
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&self_pay, &allowed, |_| true),
        None
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_select_auto_trampoline_hop_prepends_for_unreachable_invoice_hint() {
    init_tracing();

    let mut network = MockNetworkGraph::new(4);
    let source = network.keys[1];
    network.set_source(source);
    let hub = network.keys[2];
    let remote_lsp = network.keys[3];
    let seller = network.keys[4];
    let allowed = [hub.into()];

    network.add_edge(1, 2, Some(10_000), Some(0));

    // Invoice hints a remote LSP that is unreachable in the local graph -> prepend allowed hub.
    let remote_hint_payment = SendPaymentDataBuilder::new(seller.into(), 1_000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(200))
        .trampoline_hops(Some(vec![remote_lsp.into()]))
        .build()
        .expect("valid payment");
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&remote_hint_payment, &allowed, |_| true),
        Some(hub.into())
    );

    // Invoice hints our directly connected hub -> already reachable, do not prepend.
    let local_hint_payment = SendPaymentDataBuilder::new(seller.into(), 1_000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(200))
        .trampoline_hops(Some(vec![hub.into()]))
        .build()
        .expect("valid payment");
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&local_hint_payment, &allowed, |_| true),
        None
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_select_auto_trampoline_hop_requires_single_channel_for_mpp_outer_leg() {
    init_tracing();

    let mut network = MockNetworkGraph::new(4);
    let source = network.keys[1];
    network.set_source(source);
    let hub_split = network.keys[2];
    let hub_single = network.keys[3];
    let seller = network.keys[4];

    // hub_split has two parallel channels summing to 1_200, but neither single channel can carry
    // 1_050; hub_single has one single channel of 1_100.
    network.add_edge(1, 2, Some(600), Some(0));
    network.add_edge(1, 2, Some(600), Some(0));
    network.add_edge(1, 3, Some(1_100), Some(0));

    let mpp = SendPaymentDataBuilder::new(seller.into(), 1_000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(50))
        .allow_mpp(true)
        .build()
        .expect("valid mpp payment");

    // Must choose hub_single over hub_split because the outer trampoline leg is always single-path.
    assert_eq!(
        network.graph.select_auto_trampoline_hop(
            &mpp,
            &[hub_split.into(), hub_single.into()],
            |_| true,
        ),
        Some(hub_single.into())
    );
    // If only split channels are allowed, must return None rather than selecting an unroutable hub.
    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&mpp, &[hub_split.into()], |_| true),
        None
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_select_auto_trampoline_hop_filters_tlc_min_value_and_expiry_delta() {
    init_tracing();

    let mut network = MockNetworkGraph::new(5);
    let source = network.keys[1];
    network.set_source(source);
    let hub_high_min = network.keys[2];
    let hub_high_expiry = network.keys[3];
    let hub_valid = network.keys[4];
    let seller = network.keys[5];

    // hub_high_min has higher liquidity (2_000) but tlc_minimum_value = 1_500 > required (1_050).
    network.add_edge_with_config(1, 2, Some(2_000), Some(0), Some(1_500), None, None, None);
    // hub_high_expiry has even higher liquidity (5_000) but tlc_expiry_delta > DEFAULT_TLC_EXPIRY_DELTA.
    network.add_edge_with_config(
        1,
        3,
        Some(5_000),
        Some(0),
        Some(0),
        None,
        None,
        Some(DEFAULT_TLC_EXPIRY_DELTA + 1),
    );
    // hub_valid satisfies all outer-leg channel filters.
    network.add_edge_with_config(
        1,
        4,
        Some(1_500),
        Some(0),
        Some(0),
        None,
        None,
        Some(DEFAULT_TLC_EXPIRY_DELTA),
    );

    let mpp = SendPaymentDataBuilder::new(seller.into(), 1_000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(50))
        .allow_mpp(true)
        .build()
        .expect("valid mpp payment");

    assert_eq!(
        network.graph.select_auto_trampoline_hop(
            &mpp,
            &[
                hub_high_min.into(),
                hub_high_expiry.into(),
                hub_valid.into()
            ],
            |_| true,
        ),
        Some(hub_valid.into())
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_select_auto_trampoline_hop_mpp_falls_back_when_direct_channel_drained() {
    init_tracing();

    let mut network = MockNetworkGraph::new(3);
    let source = network.keys[1];
    network.set_source(source);
    let target = network.keys[2];
    let hub = network.keys[3];

    // Direct channel to target has capacity 5_000, but 0 outbound liquidity (drained/inbound-only).
    // Add all edges before applying the in-memory OwnedChannelUpdateEvent since `add_edge` reloads
    // from store.
    network.add_edge(1, 2, Some(5_000), Some(0));
    network.add_edge(1, 3, Some(5_000), Some(0));
    let direct_outpoint = network.edges[0].2.clone();
    network.graph.process_owned_channel_update_event(
        crate::fiber::graph::OwnedChannelUpdateEvent::Updated(
            direct_outpoint,
            source.into(),
            crate::fiber::graph::ChannelUpdateInfo {
                timestamp: now_timestamp_as_millis_u64(),
                enabled: true,
                outbound_liquidity: Some(0),
                tlc_expiry_delta: TLC_EXPIRY_DELTA_IN_TESTS,
                tlc_minimum_value: 0,
                fee_rate: 0,
            },
        ),
    );

    let mpp = SendPaymentDataBuilder::new(target.into(), 1_000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(50))
        .allow_mpp(true)
        .build()
        .expect("valid mpp payment");

    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&mpp, &[hub.into()], |_| true),
        Some(hub.into()),
        "0-outbound direct channel must not block MPP fallback to trampoline peer"
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_select_auto_trampoline_hop_mpp_tlc_min_value_reprobe() {
    init_tracing();

    let run_case = |direct_outbound: u128, direct_min_tlc: u128| {
        let mut network = MockNetworkGraph::new(3);
        let source = network.keys[1];
        network.set_source(source);
        let target = network.keys[2];
        let hub = network.keys[3];

        network.add_edge_with_config(
            1,
            2,
            Some(5_000),
            Some(0),
            Some(direct_min_tlc),
            None,
            None,
            None,
        );
        network.add_edge(1, 3, Some(5_000), Some(0));
        let direct_outpoint = network.edges[0].2.clone();
        network.graph.process_owned_channel_update_event(
            crate::fiber::graph::OwnedChannelUpdateEvent::Updated(
                direct_outpoint,
                source.into(),
                crate::fiber::graph::ChannelUpdateInfo {
                    timestamp: now_timestamp_as_millis_u64(),
                    enabled: true,
                    outbound_liquidity: Some(direct_outbound),
                    tlc_expiry_delta: TLC_EXPIRY_DELTA_IN_TESTS,
                    tlc_minimum_value: direct_min_tlc,
                    fee_rate: 0,
                },
            ),
        );

        let mpp = SendPaymentDataBuilder::new(target.into(), 1_000, Hash256::default())
            .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
            .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .max_fee_amount(Some(50))
            .allow_mpp(true)
            .build()
            .expect("valid mpp payment");

        (
            network
                .graph
                .select_auto_trampoline_hop(&mpp, &[hub.into()], |_| true),
            Pubkey::from(hub),
        )
    };

    // (outbound=50, min=100): re-probing at min=100 exceeds outbound=50 -> falls back to hub.
    let (res, hub) = run_case(50, 100);
    assert_eq!(res, Some(hub));

    // (outbound=5_000, min=2_000): min exceeds payment amount (1_000) -> falls back to hub.
    let (res, hub) = run_case(5_000, 2_000);
    assert_eq!(res, Some(hub));

    // (outbound=5_000, min=100): re-probing at min=100 succeeds locally -> must stay on local MPP.
    let (res, _) = run_case(5_000, 100);
    assert_eq!(res, None);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_select_auto_trampoline_hop_skips_history_penalized_peer() {
    init_tracing();

    let mut network = MockNetworkGraph::new(4);
    let source = network.keys[1];
    network.set_source(source);
    let hub_primary = network.keys[2];
    let hub_backup = network.keys[3];
    let seller = network.keys[4];

    network.add_edge(1, 2, Some(5_000), Some(0));
    let primary_outpoint = network.edges[0].2.clone();
    network.add_edge(1, 3, Some(2_000), Some(0));

    let payment = SendPaymentDataBuilder::new(seller.into(), 1_000, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(100))
        .build()
        .expect("valid payment");
    let allowed = [hub_primary.into(), hub_backup.into()];

    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&payment, &allowed, |_| true),
        Some(hub_primary.into())
    );

    // Penalize hub_primary in PaymentHistory via TemporaryChannelFailure on source -> hub_primary.
    let attempt = fiber_types::Attempt {
        id: 1,
        try_limit: 1,
        tried_times: 1,
        hash: Hash256::default(),
        status: fiber_types::AttemptStatus::Created,
        payment_hash: Hash256::default(),
        route: fiber_types::SessionRoute {
            nodes: vec![
                fiber_types::SessionRouteNode {
                    pubkey: source.into(),
                    amount: 1_000,
                    channel_outpoint: primary_outpoint.clone(),
                },
                fiber_types::SessionRouteNode {
                    pubkey: hub_primary.into(),
                    amount: 1_000,
                    channel_outpoint: OutPoint::default(),
                },
            ],
        },
        route_hops: vec![],
        session_key: [0u8; 32],
        preimage: None,
        created_at: now_timestamp_as_millis_u64(),
        last_updated_at: now_timestamp_as_millis_u64(),
        last_error: None,
        upstream_tlc_key: None,
    };
    network.graph.record_attempt_fail(
        &attempt,
        fiber_types::TlcErr::new_channel_fail(
            fiber_types::TlcErrorCode::TemporaryChannelFailure,
            hub_primary.into(),
            primary_outpoint,
            None,
        ),
        false,
    );

    assert_eq!(
        network
            .graph
            .select_auto_trampoline_hop(&payment, &allowed, |_| true),
        Some(hub_backup.into()),
        "history-penalized hub_primary should be skipped in favor of healthy hub_backup"
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_fiber_config_default_trampoline_nodes_parsing_and_default() {
    use clap_serde_derive::ClapSerde;
    use std::str::FromStr;

    let default_config = crate::FiberConfig::default();
    assert!(default_config.default_trampoline_nodes().is_empty());

    let hub: Pubkey = crate::gen_rand_fiber_public_key();
    let hex_no_prefix = hex::encode(hub.serialize());
    let hex_with_prefix = format!("0x{hex_no_prefix}");
    assert_eq!(Pubkey::from_str(&hex_no_prefix).expect("parse hex"), hub);
    assert_eq!(
        Pubkey::from_str(&hex_with_prefix).expect("parse 0x hex"),
        hub
    );
    assert!(Pubkey::from_str("not-a-pubkey").is_err());

    // Valid 65-byte uncompressed secp256k1 keys must be rejected cleanly without panicking.
    let uncompressed = secp256k1::PublicKey::from(hub).serialize_uncompressed();
    assert_eq!(uncompressed.len(), 65);
    assert!(Pubkey::from_slice(&uncompressed).is_err());
    let uncompressed_hex = hex::encode(uncompressed);
    assert!(Pubkey::from_str(&uncompressed_hex).is_err());
    assert!(Pubkey::from_str(&format!("0x{uncompressed_hex}")).is_err());

    let yaml = format!("default_trampoline_nodes:\n  - \"{hex_no_prefix}\"\n");
    let opt: <crate::FiberConfig as ClapSerde>::Opt =
        serde_yaml::from_str(&yaml).expect("parse fiber config yaml");
    let parsed = crate::FiberConfig::from(opt);
    assert_eq!(parsed.default_trampoline_nodes(), &[hub]);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_graph_fail_node_avoids_unattempted_public_and_owned_sibling_channels() {
    use crate::fiber::graph::{ChannelInfo, OwnedChannelUpdateEvent};
    use fiber_types::{
        Attempt, AttemptStatus, ChannelUpdateInfo, Hash256, SessionRoute, SessionRouteNode, TlcErr,
        TlcErrorCode,
    };

    struct ClearMockedTime;
    impl Drop for ClearMockedTime {
        fn drop(&mut self) {
            crate::clear_mocked_time();
        }
    }
    let _clear_mocked_time = ClearMockedTime;

    let mut network = MockNetworkGraph::new(4);
    let source: Pubkey = network.keys[0].into();
    let hub: Pubkey = network.keys[1].into();
    let alt_hub: Pubkey = network.keys[2].into();
    let target: Pubkey = network.keys[3].into();

    network.graph.always_process_gossip_message = false;

    // Add two cheap public channels hub -> target (pub_ch1, pub_ch2) and a pricier fallback alt_hub -> target.
    network.add_edge_with_config(1, 3, Some(1_000_000_000), Some(0), None, None, None, None);
    network.add_edge_with_config(1, 3, Some(1_000_000_000), Some(100), None, None, None, None);
    network.add_edge_with_config(2, 3, Some(1_000_000_000), Some(500), None, None, None, None);
    let pub_ch2 = network.edges[1].2.clone();

    let now = now_timestamp_as_millis_u64();
    let mk_owned_channel = |seed: u8, peer: Pubkey, fee_rate: u64| {
        let outpoint = OutPoint::from_slice(&[seed; 36]).unwrap();
        let (node1, node2) = if source < peer {
            (source, peer)
        } else {
            (peer, source)
        };
        let update = ChannelUpdateInfo {
            timestamp: now,
            enabled: true,
            outbound_liquidity: Some(1_000_000_000),
            tlc_expiry_delta: TLC_EXPIRY_DELTA_IN_TESTS,
            tlc_minimum_value: 0,
            fee_rate,
        };
        ChannelInfo {
            channel_outpoint: outpoint,
            timestamp: now,
            features: 0,
            node1,
            node2,
            capacity: 1_000_000_000,
            udt_type_script: None,
            update_of_node1: Some(update),
            update_of_node2: Some(update),
        }
    };

    let owned_ch1 = mk_owned_channel(0xA1, hub, 0);
    let owned_ch2 = mk_owned_channel(0xA2, hub, 100);
    let owned_alt = mk_owned_channel(0xA3, alt_hub, 500);
    let owned_ch2_outpoint = owned_ch2.channel_outpoint.clone();
    for ch in [owned_ch1, owned_ch2, owned_alt] {
        network
            .graph
            .process_owned_channel_update_event(OwnedChannelUpdateEvent::Up(ch));
    }

    let initial_route = network
        .graph
        .find_path(
            source,
            target,
            Some(1_000_000),
            Some(100_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            false,
        )
        .expect("initial route via hub should exist");
    assert_eq!(initial_route.len(), 2);
    assert_eq!(initial_route[0].target, hub);

    let attempt = Attempt {
        upstream_tlc_key: None,
        id: 1,
        hash: Hash256::default(),
        try_limit: 3,
        tried_times: 1,
        payment_hash: Hash256::default(),
        route: SessionRoute {
            nodes: vec![
                SessionRouteNode {
                    pubkey: source,
                    amount: initial_route[0].amount_received,
                    channel_outpoint: initial_route[0].channel_outpoint.clone(),
                },
                SessionRouteNode {
                    pubkey: hub,
                    amount: initial_route[1].amount_received,
                    channel_outpoint: initial_route[1].channel_outpoint.clone(),
                },
                SessionRouteNode {
                    pubkey: target,
                    amount: 1_000_000,
                    channel_outpoint: OutPoint::default(),
                },
            ],
        },
        route_hops: vec![],
        session_key: [0; 32],
        preimage: None,
        created_at: now,
        last_updated_at: now,
        last_error: None,
        status: AttemptStatus::Created,
    };

    let need_retry = network.graph.record_attempt_fail_at_hop(
        &attempt,
        TlcErr::new(TlcErrorCode::PermanentNodeFailure),
        1,
    );
    assert!(need_retry);
    crate::set_mocked_time(now_timestamp_as_millis_u64());

    // Both the unattempted owned sibling channel and unattempted public sibling channel are penalized.
    assert_eq!(
        network.graph.history.eval_probability(
            source,
            hub,
            &owned_ch2_outpoint,
            1_000_000,
            1_000_000_000
        ),
        0.0
    );
    assert_eq!(
        network
            .graph
            .history
            .eval_probability(hub, target, &pub_ch2, 1_000_000, 1_000_000_000),
        0.0
    );

    let retry_route = network
        .graph
        .find_path(
            source,
            target,
            Some(1_000_000),
            Some(100_000),
            None,
            FINAL_TLC_EXPIRY_DELTA_IN_TESTS,
            MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            false,
            &[],
            &Default::default(),
            false,
        )
        .expect("fallback route via alt_hub should succeed");
    assert_eq!(retry_route.len(), 2);
    assert_eq!(retry_route[0].target, alt_hub);

    // OwnedChannelUpdateEvent::Down removes the owned channel from history's node map.
    network
        .graph
        .process_owned_channel_update_event(OwnedChannelUpdateEvent::Down(
            owned_ch2_outpoint.clone(),
        ));
    assert!(!network
        .graph
        .history
        .nodes_to_channel_map
        .get(&hub)
        .is_some_and(|set| set.contains(&owned_ch2_outpoint)));
    assert!(!network
        .graph
        .history
        .nodes_to_channel_map
        .get(&source)
        .is_some_and(|set| set.contains(&owned_ch2_outpoint)));
}

#[test]
fn test_graph_find_path_max_capacity_returns_bottleneck() {
    init_tracing();

    let mut network = MockNetworkGraph::new(5);
    let node1 = network.keys[1];
    let node4 = network.keys[4];
    network.set_source(node1);

    // Case 1: Asymmetric single path 1 --(100)--> 2 --(1000)--> 4.
    // Max-capacity must return the bottleneck (100), not the last hop (1000).
    network.add_edge(1, 2, Some(100), Some(0));
    network.add_edge(2, 4, Some(1000), Some(0));

    let payment_data = SendPaymentDataBuilder::new(node4.into(), 50, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(1000))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .expect("valid payment data");
    let payment_state = SendPaymentState::with_channel_stats(
        payment_data,
        GraphChannelStat::new(Some(network.graph.channel_stats())),
    );
    assert_eq!(
        network
            .graph
            .find_path_max_capacity(&payment_state)
            .unwrap(),
        100
    );

    // Case 2: Alternative path 1 --(300)--> 3 --(400)--> 4.
    // Max-capacity must return the wider path's bottleneck (300), not 400 or 1000.
    network.add_edge(1, 3, Some(300), Some(0));
    network.add_edge(3, 4, Some(400), Some(0));

    assert_eq!(
        network
            .graph
            .find_path_max_capacity(&payment_state)
            .unwrap(),
        300
    );
}

#[test]
fn test_graph_find_path_max_capacity_with_hop_hints() {
    init_tracing();

    let mut network = MockNetworkGraph::new(5);
    let node1 = network.keys[1];
    let node2 = network.keys[2];
    let node3 = network.keys[3];
    network.set_source(node1);

    // Case 1: 2-hop path where the last hop is only known via a private hop hint.
    network.add_edge(1, 2, Some(500), Some(0));
    let hinted_channel_1 = OutPoint::from_slice(&[41; 36]).unwrap();
    let payment_data = SendPaymentDataBuilder::new(node3.into(), 100, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(1000))
        .allow_mpp(true)
        .max_parts(Some(2))
        .hop_hints(vec![HopHint {
            pubkey: node2.into(),
            channel_outpoint: hinted_channel_1.clone(),
            fee_rate: 0,
            tlc_expiry_delta: TLC_EXPIRY_DELTA_IN_TESTS,
        }])
        .build()
        .expect("valid payment data");
    let payment_state = SendPaymentState::with_channel_stats(
        payment_data,
        GraphChannelStat::new(Some(network.graph.channel_stats())),
    );
    // Must discover the hinted route and return the public prefix bottleneck (500), not u128::MAX.
    assert_eq!(
        network
            .graph
            .find_path_max_capacity(&payment_state)
            .unwrap(),
        500
    );

    // Case 2: Multiple hop hints from the same relay node where the first fits locally
    // but exceeds the end-to-end expiry limit after traversing upstream hops.
    let mut network2 = MockNetworkGraph::new(5);
    let n1 = network2.keys[1];
    let n2 = network2.keys[2];
    let n3 = network2.keys[3];
    network2.set_source(n1);
    network2.graph.set_fixed_rand_expiry_delta(0);
    network2.add_edge_with_config(
        1,
        4,
        Some(500),
        Some(0),
        Some(0),
        None,
        None,
        Some(TLC_EXPIRY_DELTA_IN_TESTS),
    );
    network2.add_edge_with_config(
        4,
        2,
        Some(500),
        Some(0),
        Some(0),
        None,
        None,
        Some(TLC_EXPIRY_DELTA_IN_TESTS),
    );
    let expiry_limit = FINAL_TLC_EXPIRY_DELTA_IN_TESTS + 3 * TLC_EXPIRY_DELTA_IN_TESTS;
    let hinted_tight = OutPoint::from_slice(&[42; 36]).unwrap();
    let hinted_wide = OutPoint::from_slice(&[43; 36]).unwrap();
    let payment_data_2 = SendPaymentDataBuilder::new(n3.into(), 100, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(expiry_limit)
        .max_fee_amount(Some(1000))
        .allow_mpp(true)
        .max_parts(Some(2))
        .hop_hints(vec![
            HopHint {
                pubkey: n2.into(),
                channel_outpoint: hinted_wide,
                fee_rate: 0,
                // Fits alone (final + 3*delta <= limit), but adding upstream hop 4->2 exceeds limit.
                tlc_expiry_delta: 3 * TLC_EXPIRY_DELTA_IN_TESTS,
            },
            HopHint {
                pubkey: n2.into(),
                channel_outpoint: hinted_tight,
                fee_rate: 0,
                tlc_expiry_delta: TLC_EXPIRY_DELTA_IN_TESTS,
            },
        ])
        .build()
        .expect("valid payment data");
    let payment_state_2 = SendPaymentState::with_channel_stats(
        payment_data_2,
        GraphChannelStat::new(Some(network2.graph.channel_stats())),
    );
    assert_eq!(
        network2
            .graph
            .find_path_max_capacity(&payment_state_2)
            .unwrap(),
        500
    );

    // Case 3: Direct 1-hop private hint from source returns u128::MAX.
    let payment_data_3 = SendPaymentDataBuilder::new(node3.into(), 100, Hash256::default())
        .final_tlc_expiry_delta(FINAL_TLC_EXPIRY_DELTA_IN_TESTS)
        .tlc_expiry_limit(MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(1000))
        .allow_mpp(true)
        .max_parts(Some(2))
        .hop_hints(vec![HopHint {
            pubkey: node1.into(),
            channel_outpoint: OutPoint::from_slice(&[44; 36]).unwrap(),
            fee_rate: 0,
            tlc_expiry_delta: TLC_EXPIRY_DELTA_IN_TESTS,
        }])
        .build()
        .expect("valid payment data");
    let payment_state_3 = SendPaymentState::with_channel_stats(
        payment_data_3,
        GraphChannelStat::new(Some(network.graph.channel_stats())),
    );
    assert_eq!(
        network
            .graph
            .find_path_max_capacity(&payment_state_3)
            .unwrap(),
        u128::MAX
    );
}
