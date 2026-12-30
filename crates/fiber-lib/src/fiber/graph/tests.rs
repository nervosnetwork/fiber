use super::*;

impl<S> NetworkGraph<S>
where
    S: NetworkGraphStateStore
        + ChannelActorStateStore
        + GossipMessageStore
        + Clone
        + Send
        + Sync
        + 'static,
{
    pub(crate) fn set_fixed_rand_expiry_delta(&mut self, expiry_delta: u64) {
        self.fixed_rand_expiry_delta = Some(expiry_delta);
    }
}

#[test]
fn default_rate_fits_when_the_tenfold_estimate_does_not() {
    let generous = vec![1_010, 1_000];
    let minimal = vec![101, 1_000];
    let (chosen, routing) =
        choose_jit_trampoline_fees(generous.clone(), minimal.clone(), 1_010, 1_000, 2_010).unwrap();
    assert_eq!(chosen, generous);
    assert_eq!(routing, 1_010);

    let (chosen, routing) =
        choose_jit_trampoline_fees(generous.clone(), minimal.clone(), 101, 1_000, 1_101).unwrap();
    assert_eq!(chosen, minimal);
    assert_eq!(routing, 101);

    assert!(choose_jit_trampoline_fees(generous, minimal, 100, 1_000, 1_100).is_err());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_jit_multihop_trampoline_scales_intermediate_fee_under_default_fee_rate() {
    use crate::fiber::payment::SendPaymentDataBuilder;
    use crate::fiber::types::ChannelAnnouncement;
    use crate::gen_rand_fiber_private_key;
    use crate::store::open_store;
    use crate::tests::test_utils::TempDir;
    use ckb_types::packed::OutPoint;
    use ckb_types::prelude::{Builder, Entity, Pack};
    use fiber_types::{ChannelUpdate, ChannelUpdateMessageFlags};

    let tmp = TempDir::new("jit_multihop_scale");
    let store = open_store(tmp.as_ref()).expect("open store");
    let source_sk = gen_rand_fiber_private_key();
    let p1_sk = gen_rand_fiber_private_key();
    let t1_sk = gen_rand_fiber_private_key();
    let lsp_sk = gen_rand_fiber_private_key();
    let receiver_sk = gen_rand_fiber_private_key();
    let source_pk = source_sk.pubkey();
    let p1_pk = p1_sk.pubkey();
    let t1_pk = t1_sk.pubkey();
    let lsp_pk = lsp_sk.pubkey();
    let receiver_pk = receiver_sk.pubkey();

    let mut graph = NetworkGraph::new(store, source_pk, true);
    graph.always_process_gossip_message = true;
    let ts = crate::now_timestamp_as_millis_u64();
    let chain_hash = crate::fiber::network::get_chain_hash();
    for (i, sk) in [source_sk, p1_sk, t1_sk, lsp_sk].iter().enumerate() {
        graph
            .store
            .save_node_announcement(crate::fiber::types::NodeAnnouncement::new_signed(
                format!("node{i}").as_str().into(),
                fiber_types::FeatureVector::default(),
                vec![],
                sk,
                chain_hash,
                ts,
                0,
                Default::default(),
                env!("CARGO_PKG_VERSION").to_string(),
            ));
    }
    let make_edge = |graph: &mut NetworkGraph<crate::store::Store>,
                     a: Pubkey,
                     b: Pubkey,
                     seed: u8,
                     cap: u128| {
        let outpoint = OutPoint::new_builder()
            .tx_hash([seed; 32].pack())
            .index(0u32)
            .build();
        let (node1_pk, node2_pk) = if a < b { (a, b) } else { (b, a) };
        let ckb_key = secp256k1::Keypair::from_secret_key(
            secp256k1::SECP256K1,
            &gen_rand_fiber_private_key().0,
        )
        .x_only_public_key()
        .0;
        let chain_hash = crate::fiber::network::get_chain_hash();
        let base_ts = ts + u64::from(seed) * 10;
        graph.store.save_channel_announcement(
            base_ts,
            ChannelAnnouncement {
                chain_hash,
                channel_outpoint: outpoint.clone(),
                node1_id: node1_pk,
                node2_id: node2_pk,
                node1_signature: None,
                node2_signature: None,
                capacity: cap,
                ckb_key,
                ckb_signature: None,
                udt_type_script: None,
                features: 0,
            },
        );
        for (offset, flags) in [
            (1, ChannelUpdateMessageFlags::UPDATE_OF_NODE1),
            (2, ChannelUpdateMessageFlags::UPDATE_OF_NODE2),
        ] {
            graph.store.save_channel_update(ChannelUpdate {
                signature: None,
                chain_hash,
                channel_outpoint: outpoint.clone(),
                timestamp: base_ts + offset,
                message_flags: flags,
                channel_flags: fiber_types::ChannelUpdateChannelFlags::empty(),
                tlc_expiry_delta: 1_333,
                tlc_minimum_value: 0,
                tlc_fee_proportional_millionths: 0,
            });
        }
        graph.reload_from_store();
    };
    make_edge(&mut graph, source_pk, p1_pk, 1, 100_000_000_000);
    make_edge(&mut graph, p1_pk, t1_pk, 2, 100_000_000_000);

    let final_amount = 10_000_000_000u128;
    let open_fee = 200_000_000u128;
    let hops = [t1_pk, lsp_pk];
    let generous = graph
        .jit_trampoline_hop_fees(final_amount, open_fee, &hops, 10)
        .expect("generous fees");
    let minimal = graph
        .jit_trampoline_hop_fees(final_amount, open_fee, &hops, 1)
        .expect("minimal fees");
    assert!(generous[0] > minimal[0]);

    // Choose a budget strictly between minimal and generous so the old 10x -> 1x cliff
    // discarded the surplus instead of scaling T1's fee upward.
    let routing_budget = minimal[0] + (generous[0] - minimal[0]) / 2;
    let max_fee_amount = open_fee + routing_budget;
    let payment_data = SendPaymentDataBuilder::new(receiver_pk, final_amount, Hash256::default())
        .final_tlc_expiry_delta(1_333)
        .tlc_expiry_limit(crate::fiber::config::MAX_PAYMENT_TLC_EXPIRY_LIMIT)
        .max_fee_amount(Some(max_fee_amount))
        .build()
        .expect("payment data");
    let state: SendPaymentState = payment_data.into();

    let planned = graph
        .plan_jit_trampoline_route(
            source_pk,
            final_amount,
            max_fee_amount,
            open_fee,
            &hops,
            &state,
        )
        .expect("plan scaled multihop jit route");
    assert_eq!(planned.fees.len(), 2);
    assert_eq!(planned.fees[1], open_fee);
    assert!(
        planned.fees[0] > minimal[0] && planned.fees[0] <= routing_budget,
        "expected scaled T1 fee in ({}, {}], got {}",
        minimal[0],
        routing_budget,
        planned.fees[0]
    );
}
