use crate::fiber::history::output_direction;
use crate::fiber::history::{Direction, DEFAULT_BIMODAL_DECAY_TIME};
use crate::fiber::history::{InternalPairResult, InternalResult};
use crate::fiber::history::{PaymentHistory, TimedResult};
use crate::fiber::SessionRouteNode;
use crate::store::Store;
use crate::test_utils::generate_store;
#[cfg(not(target_arch = "wasm32"))]
use crate::TempDir;
use crate::{
    gen_rand_channel_outpoint, gen_rand_fiber_public_key, init_tracing, now_timestamp_as_millis_u64,
};
use ckb_types::packed::OutPoint;
use fiber_types::{TlcErr, TlcErrData, TlcErrorCode};

trait Round {
    fn round_to_2(self) -> f64;
}

impl Round for f64 {
    fn round_to_2(self) -> f64 {
        (self * 100.0).round() / 100.0
    }
}

struct MockHistory {
    pub history: PaymentHistory<Store>,
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(dead_code)]
    pub temp_dir: TempDir,
}

impl MockHistory {
    #[allow(unused)]
    fn new() -> Self {
        let (store, temp_dir) = generate_store();
        let history = PaymentHistory::new(gen_rand_fiber_public_key(), None, store);
        #[cfg(not(target_arch = "wasm32"))]
        return Self { history, temp_dir };
        #[cfg(target_arch = "wasm32")]
        return Self { history };
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_demo() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let channel_outpoint = OutPoint::default();
    let direction = Direction::Forward;

    let result1 = TimedResult {
        fail_time: 1,
        fail_amount: 2,
        success_time: 3,
        success_amount: 4,
    };
    history.add_result(channel_outpoint.clone(), direction, result1);
    assert_eq!(
        history.get_result(&channel_outpoint.clone(), direction),
        Some(&result1)
    );

    let channel_outpoint2 = gen_rand_channel_outpoint();
    let result2 = TimedResult {
        fail_time: 5,
        fail_amount: 6,
        success_time: 7,
        success_amount: 8,
    };

    history.add_result(channel_outpoint2.clone(), Direction::Backward, result2);
    assert_eq!(
        history.get_result(&channel_outpoint2, Direction::Backward),
        Some(&result2)
    );
    assert_eq!(
        history.get_result(&channel_outpoint2, Direction::Forward),
        None,
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_trampoline_failure_does_not_mark_outer_route_history() {
    let source = gen_rand_fiber_public_key();
    let trampoline = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let nodes = vec![
        SessionRouteNode {
            pubkey: source,
            amount: 1100,
            channel_outpoint: gen_rand_channel_outpoint(),
        },
        SessionRouteNode {
            pubkey: trampoline,
            amount: 1000,
            channel_outpoint: gen_rand_channel_outpoint(),
        },
        SessionRouteNode {
            pubkey: target,
            amount: 1000,
            channel_outpoint: gen_rand_channel_outpoint(),
        },
    ];
    for (error_code, expected_retry) in [
        (TlcErrorCode::FeeInsufficient, false),
        (TlcErrorCode::IncorrectOrUnknownPaymentDetails, false),
    ] {
        let tlc_err = TlcErr {
            error_code,
            extra_data: Some(TlcErrData::TrampolineFailed {
                node_id: trampoline,
                inner_error_packet: vec![1, 2, 3],
            }),
        };

        let mut result = InternalResult::default();
        let need_retry = result.record_payment_fail(&nodes, tlc_err);

        assert_eq!(need_retry, expected_retry);
        assert!(result.pairs.is_empty());
        assert!(result.nodes_to_channel_map.is_empty());
        assert!(result.fail_node.is_none());
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_authenticated_error_hop_rejects_forged_channel_attribution() {
    let node_a = gen_rand_fiber_public_key();
    let node_b = gen_rand_fiber_public_key();
    let node_c = gen_rand_fiber_public_key();
    let node_d = gen_rand_fiber_public_key();
    let channel_ab = gen_rand_channel_outpoint();
    let channel_bc = gen_rand_channel_outpoint();
    let channel_cd = gen_rand_channel_outpoint();
    let route = vec![
        SessionRouteNode {
            pubkey: node_a,
            amount: 1000,
            channel_outpoint: channel_ab.clone(),
        },
        SessionRouteNode {
            pubkey: node_b,
            amount: 900,
            channel_outpoint: channel_bc,
        },
        SessionRouteNode {
            pubkey: node_c,
            amount: 800,
            channel_outpoint: channel_cd.clone(),
        },
        SessionRouteNode {
            pubkey: node_d,
            amount: 700,
            channel_outpoint: OutPoint::default(),
        },
    ];

    let forged_error = TlcErr::new_channel_fail(
        TlcErrorCode::PermanentChannelFailure,
        node_c,
        channel_cd.clone(),
        None,
    );

    let mut result = InternalResult::default();
    let need_retry = result.record_payment_fail_at_hop(&route, 1, forged_error);

    assert!(need_retry);
    assert!(result
        .pairs
        .keys()
        .all(|(outpoint, _)| outpoint != &channel_cd));
    assert!(result
        .pairs
        .keys()
        .any(|(outpoint, _)| outpoint == &channel_ab));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_remove_tlc_fail_decode_fallback_does_not_record_history() {
    let route = vec![
        SessionRouteNode {
            pubkey: gen_rand_fiber_public_key(),
            amount: 1000,
            channel_outpoint: gen_rand_channel_outpoint(),
        },
        SessionRouteNode {
            pubkey: gen_rand_fiber_public_key(),
            amount: 900,
            channel_outpoint: gen_rand_channel_outpoint(),
        },
        SessionRouteNode {
            pubkey: gen_rand_fiber_public_key(),
            amount: 800,
            channel_outpoint: gen_rand_channel_outpoint(),
        },
    ];

    let mut result = InternalResult::default();
    let need_retry =
        result.record_payment_fail(&route, TlcErr::new(TlcErrorCode::InvalidOnionError));

    assert!(!need_retry);
    assert!(result.pairs.is_empty());
    assert!(result.nodes_to_channel_map.is_empty());
    assert!(result.fail_node.is_none());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_authenticated_downstream_channel_failure_records_only_failed_channel() {
    let node_a = gen_rand_fiber_public_key();
    let node_b = gen_rand_fiber_public_key();
    let node_c = gen_rand_fiber_public_key();
    let node_d = gen_rand_fiber_public_key();
    let channel_ab = gen_rand_channel_outpoint();
    let channel_bc = gen_rand_channel_outpoint();
    let channel_cd = gen_rand_channel_outpoint();
    let route = vec![
        SessionRouteNode {
            pubkey: node_a,
            amount: 1000,
            channel_outpoint: channel_ab.clone(),
        },
        SessionRouteNode {
            pubkey: node_b,
            amount: 900,
            channel_outpoint: channel_bc.clone(),
        },
        SessionRouteNode {
            pubkey: node_c,
            amount: 800,
            channel_outpoint: channel_cd.clone(),
        },
        SessionRouteNode {
            pubkey: node_d,
            amount: 700,
            channel_outpoint: OutPoint::default(),
        },
    ];

    let channel_error = TlcErr::new_channel_fail(
        TlcErrorCode::PermanentChannelFailure,
        node_c,
        channel_cd.clone(),
        None,
    );

    let mut result = InternalResult::default();
    let need_retry = result.record_payment_fail_at_hop(&route, 2, channel_error);

    assert!(need_retry);
    assert!(result
        .pairs
        .keys()
        .any(|(outpoint, _)| outpoint == &channel_cd));
    assert!(result
        .pairs
        .keys()
        .all(|(outpoint, _)| outpoint != &channel_ab && outpoint != &channel_bc));
    assert!(result.fail_node.is_none());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_authenticated_final_hop_error_without_extra_data_records_history() {
    let node_a = gen_rand_fiber_public_key();
    let node_b = gen_rand_fiber_public_key();
    let node_c = gen_rand_fiber_public_key();
    let channel_ab = gen_rand_channel_outpoint();
    let channel_bc = gen_rand_channel_outpoint();
    let route = vec![
        SessionRouteNode {
            pubkey: node_a,
            amount: 1000,
            channel_outpoint: channel_ab.clone(),
        },
        SessionRouteNode {
            pubkey: node_b,
            amount: 900,
            channel_outpoint: channel_bc.clone(),
        },
        SessionRouteNode {
            pubkey: node_c,
            amount: 800,
            channel_outpoint: OutPoint::default(),
        },
    ];

    let mut result = InternalResult::default();
    let need_retry = result.record_payment_fail_at_hop(
        &route,
        2,
        TlcErr::new(TlcErrorCode::IncorrectOrUnknownPaymentDetails),
    );

    assert!(!need_retry);
    assert!(result
        .pairs
        .keys()
        .any(|(outpoint, _)| outpoint == &channel_ab));
    assert!(result
        .pairs
        .keys()
        .any(|(outpoint, _)| outpoint == &channel_bc));
}

#[test]
// Not supported on wasm: using std::thread::sleep
fn test_history_with_time_pass() {
    init_tracing();
    let mock = MockHistory::new();
    let mut history = mock.history;
    let channel_outpoint = OutPoint::default();
    let direction = Direction::Forward;

    let result1 = TimedResult {
        fail_time: now_timestamp_as_millis_u64(),
        fail_amount: 1,
        success_time: 0,
        success_amount: 0,
    };
    let current_time = now_timestamp_as_millis_u64();
    history.add_result(channel_outpoint.clone(), direction, result1);
    assert_eq!(
        history.get_result(&channel_outpoint.clone(), direction),
        Some(&result1)
    );
    let node1 = gen_rand_fiber_public_key();
    let node2 = gen_rand_fiber_public_key();
    let (node1, node2) = if node1 < node2 {
        (node1, node2)
    } else {
        (node2, node1)
    };
    let mut prev_prob = 0.0;
    for i in 0..100 {
        crate::set_mocked_time(current_time + 1000 * 60 * i);
        let prob = history.eval_probability(node1, node2, &channel_outpoint, 1, 14100000000);
        eprintln!("i: {:?} prob: {:?}", i, prob);
        std::thread::sleep(std::time::Duration::from_millis(100));

        assert!(prob >= prev_prob);
        prev_prob = prob;
        if i >= 21 {
            // At i = 21, cannot_send() reaches 2 while amount = 1. Because the bimodal density
            // is strictly decreasing near 0, the exact integral P(X >= 1 | 0 <= X <= 2) is
            // slightly below 0.5 (~0.5 - 1/(4*s)); the old primitive only hit 0.5 via f64 rounding.
            assert!(prob >= 0.5 - 1e-6);
        }
        if i == 99 {
            assert!(prob >= 0.95);
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_cannot_sent() {
    let mock = MockHistory::new();
    let history = mock.history;
    let mut prev_amount = 0;
    for i in 0..1000 {
        let amount = history.cannot_send(
            10000,
            now_timestamp_as_millis_u64() - 60 * 1000 * i,
            14100000000,
        );
        eprintln!("res: {:?}", amount);
        assert!(amount >= prev_amount);
        prev_amount = amount;
    }
    assert_eq!(prev_amount, 14100000000);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_apply_channel_result() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let channel_outpoint = OutPoint::default();
    let direction = Direction::Forward;

    history.apply_pair_result(channel_outpoint.clone(), direction, 10, false, 11);
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: 11,
            fail_amount: 10,
            success_time: 0,
            success_amount: 0,
        })
    );

    let channel_outpoint2 = gen_rand_channel_outpoint();
    let direction_2 = Direction::Backward;
    history.apply_pair_result(channel_outpoint2.clone(), direction_2, 10, true, 12);
    assert_eq!(
        history.get_result(&channel_outpoint2, direction_2),
        Some(&TimedResult {
            fail_time: 0,
            fail_amount: 0,
            success_time: 12,
            success_amount: 10,
        })
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_internal_result() {
    let mut internal_result = InternalResult::default();
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = gen_rand_channel_outpoint();
    let (direction, rev_direction) = output_direction(from, target);
    internal_result.add(from, target, channel_outpoint.clone(), 10, 11, true);
    assert_eq!(internal_result.pairs.len(), 1);
    assert_eq!(
        internal_result
            .pairs
            .get(&(channel_outpoint.clone(), direction))
            .unwrap(),
        &InternalPairResult {
            amount: 11,
            success: true,
            time: 10
        }
    );

    assert_eq!(
        internal_result
            .pairs
            .get(&(channel_outpoint.clone(), rev_direction)),
        None,
    );

    assert_eq!(internal_result.pairs.len(), 1);
    internal_result.add_fail_pair(from, target, channel_outpoint.clone());
    assert_eq!(internal_result.pairs.len(), 2);

    let res = internal_result
        .pairs
        .get(&(channel_outpoint.clone(), direction))
        .unwrap();
    assert_eq!(res.amount, 0);
    assert!(!res.success);
    assert_ne!(res.time, 0);

    let res = internal_result
        .pairs
        .get(&(channel_outpoint.clone(), rev_direction))
        .unwrap();
    assert_eq!(res.amount, 0);
    assert!(!res.success);
    assert_ne!(res.time, 0);

    internal_result.add_fail_pair_balanced(from, target, channel_outpoint.clone(), 100);
    assert_eq!(internal_result.pairs.len(), 2);
    let res = internal_result
        .pairs
        .get(&(channel_outpoint, direction))
        .unwrap();
    assert_eq!(res.amount, 100);
    assert!(!res.success);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_internal_result_fail_pair() {
    let mut internal_result = InternalResult::default();
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();

    let channel_outpoint = gen_rand_channel_outpoint();
    let route = vec![
        SessionRouteNode {
            pubkey: from,
            amount: 10,
            channel_outpoint: channel_outpoint.clone(),
        },
        SessionRouteNode {
            pubkey: target,
            amount: 5,
            channel_outpoint: gen_rand_channel_outpoint(),
        },
    ];

    internal_result.fail_pair(&route, 0);
    assert_eq!(internal_result.pairs.len(), 0);

    internal_result.fail_pair(&route, 1);
    assert_eq!(internal_result.pairs.len(), 2);
    let (direction, rev_direction) = output_direction(from, target);
    let res = internal_result
        .pairs
        .get(&(channel_outpoint.clone(), direction))
        .unwrap();
    assert_eq!(res.amount, 0);
    assert!(!res.success);

    let res = internal_result
        .pairs
        .get(&(channel_outpoint, rev_direction))
        .unwrap();
    assert_eq!(res.amount, 0);
    assert!(!res.success);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_trampoline_failed_skips_outer_route_history() {
    let source = gen_rand_fiber_public_key();
    let trampoline = gen_rand_fiber_public_key();
    let route = vec![
        SessionRouteNode {
            pubkey: source,
            amount: 10,
            channel_outpoint: gen_rand_channel_outpoint(),
        },
        SessionRouteNode {
            pubkey: trampoline,
            amount: 5,
            channel_outpoint: gen_rand_channel_outpoint(),
        },
    ];

    for error_code in [
        TlcErrorCode::TemporaryNodeFailure,
        TlcErrorCode::HoldTlcTimeout,
    ] {
        let mut internal_result = InternalResult::default();
        let need_retry = internal_result.record_payment_fail(
            &route,
            TlcErr {
                error_code,
                extra_data: Some(TlcErrData::TrampolineFailed {
                    node_id: trampoline,
                    inner_error_packet: vec![1, 2, 3],
                }),
            },
        );

        assert!(!need_retry);
        assert!(internal_result.fail_node.is_none());
        assert!(internal_result.pairs.is_empty());
        assert!(internal_result.nodes_to_channel_map.is_empty());
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_internal_result_success_range_pair() {
    let mut internal_result = InternalResult::default();
    let node1 = gen_rand_fiber_public_key();
    let node2 = gen_rand_fiber_public_key();
    let node3 = gen_rand_fiber_public_key();

    let channel_outpoint1 = gen_rand_channel_outpoint();
    let channel_outpoint2 = gen_rand_channel_outpoint();
    let (direction1, _) = output_direction(node1, node2);
    let (direction2, _) = output_direction(node2, node3);
    let route = vec![
        SessionRouteNode {
            pubkey: node1,
            amount: 10,
            channel_outpoint: channel_outpoint1.clone(),
        },
        SessionRouteNode {
            pubkey: node2,
            amount: 5,
            channel_outpoint: channel_outpoint2.clone(),
        },
        SessionRouteNode {
            pubkey: node3,
            amount: 3,
            channel_outpoint: OutPoint::default(),
        },
    ];

    internal_result.succeed_range_pairs(&route, 0, 2);
    assert_eq!(internal_result.pairs.len(), 2);
    let res = internal_result
        .pairs
        .get(&(channel_outpoint1, direction1))
        .unwrap();
    assert_eq!(res.amount, 10);
    assert!(res.success);
    let res = internal_result
        .pairs
        .get(&(channel_outpoint2, direction2))
        .unwrap();
    assert_eq!(res.amount, 5);
    assert!(res.success);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_internal_result_fail_range_pair() {
    let mut internal_result = InternalResult::default();
    let node1 = gen_rand_fiber_public_key();
    let node2 = gen_rand_fiber_public_key();
    let node3 = gen_rand_fiber_public_key();
    let channel_outpoint1 = gen_rand_channel_outpoint();
    let channel_outpoint2 = gen_rand_channel_outpoint();

    let route = vec![
        SessionRouteNode {
            pubkey: node1,
            amount: 10,
            channel_outpoint: channel_outpoint1.clone(),
        },
        SessionRouteNode {
            pubkey: node2,
            amount: 5,
            channel_outpoint: channel_outpoint2.clone(),
        },
        SessionRouteNode {
            pubkey: node3,
            amount: 3,
            channel_outpoint: OutPoint::default(),
        },
    ];

    internal_result.fail_range_pairs(&route, 0, 2);
    assert_eq!(internal_result.pairs.len(), 4);

    let (direction1, rev_direction1) = output_direction(node1, node2);
    let (direction2, rev_direction2) = output_direction(node2, node3);
    let res = internal_result
        .pairs
        .get(&(channel_outpoint1.clone(), direction1))
        .unwrap();
    assert_eq!(res.amount, 0);
    assert!(!res.success);
    let res = internal_result
        .pairs
        .get(&(channel_outpoint1.clone(), rev_direction1))
        .unwrap();
    assert_eq!(res.amount, 0);
    assert!(!res.success);
    let res = internal_result
        .pairs
        .get(&(channel_outpoint2.clone(), direction2))
        .unwrap();
    assert_eq!(res.amount, 0);
    assert!(!res.success);
    let res = internal_result
        .pairs
        .get(&(channel_outpoint2.clone(), rev_direction2))
        .unwrap();
    assert_eq!(res.amount, 0);
    assert!(!res.success);

    let mock = MockHistory::new();
    let mut history = mock.history;
    history.apply_internal_result(internal_result);

    assert!(matches!(
        history.get_result(&channel_outpoint1, direction1),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            success_time: 0,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint1, rev_direction1),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            success_time: 0,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint2, direction2),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            success_time: 0,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint2, rev_direction2),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            success_time: 0,
            ..
        })
    ));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_apply_internal_result_fail_node() {
    let mut internal_result = InternalResult::default();
    let mock = MockHistory::new();
    let mut history = mock.history;
    let node1 = gen_rand_fiber_public_key();
    let node2 = gen_rand_fiber_public_key();
    let node3 = gen_rand_fiber_public_key();
    let channel_outpoint1 = gen_rand_channel_outpoint();
    let channel_outpoint2 = gen_rand_channel_outpoint();

    let route = vec![
        SessionRouteNode {
            pubkey: node1,
            amount: 10,
            channel_outpoint: channel_outpoint1.clone(),
        },
        SessionRouteNode {
            pubkey: node2,
            amount: 5,
            channel_outpoint: channel_outpoint2.clone(),
        },
        SessionRouteNode {
            pubkey: node3,
            amount: 3,
            channel_outpoint: OutPoint::default(),
        },
    ];

    internal_result.fail_node(&route, 1);
    assert_eq!(internal_result.pairs.len(), 4);

    let (direction1, rev_direction1) = output_direction(node1, node2);
    let (direction2, rev_direction2) = output_direction(node2, node3);

    history.apply_pair_result(channel_outpoint1.clone(), direction1, 10, true, 1);
    history.apply_pair_result(channel_outpoint2.clone(), direction2, 11, true, 2);
    assert!(matches!(
        history.get_result(&channel_outpoint1, direction1),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 10,
            success_time: 1,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint2, direction2),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 11,
            success_time: 2,
            ..
        })
    ));

    history.apply_internal_result(internal_result);
    assert!(matches!(
        history.get_result(&channel_outpoint1, direction1),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            success_time: 1,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint1, rev_direction1),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            success_time: 0,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint2, direction2),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            success_time: 2,
            ..
        })
    ));
    assert!(matches!(
        history.get_result(&channel_outpoint2, rev_direction2),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            success_time: 0,
            ..
        })
    ));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_fail_node_with_multiple_channels() {
    let mut internal_result = InternalResult::default();
    let mock = MockHistory::new();
    let mut history = mock.history;
    let node1 = gen_rand_fiber_public_key();
    let node2 = gen_rand_fiber_public_key();
    let node3 = gen_rand_fiber_public_key();
    let channel_outpoint1 = gen_rand_channel_outpoint();
    let channel_outpoint2 = gen_rand_channel_outpoint();
    let channel_outpoint3 = gen_rand_channel_outpoint();
    let channel_outpoint4 = gen_rand_channel_outpoint();

    let route1 = vec![
        SessionRouteNode {
            pubkey: node1,
            amount: 10,
            channel_outpoint: channel_outpoint1.clone(),
        },
        SessionRouteNode {
            pubkey: node2,
            amount: 5,
            channel_outpoint: channel_outpoint2.clone(),
        },
        SessionRouteNode {
            pubkey: node3,
            amount: 3,
            channel_outpoint: OutPoint::default(),
        },
    ];

    let route2 = vec![
        SessionRouteNode {
            pubkey: node1,
            amount: 10,
            channel_outpoint: channel_outpoint3.clone(),
        },
        SessionRouteNode {
            pubkey: node2,
            amount: 5,
            channel_outpoint: channel_outpoint4.clone(),
        },
        SessionRouteNode {
            pubkey: node3,
            amount: 3,
            channel_outpoint: OutPoint::default(),
        },
    ];

    let (direction1, rev_direction1) = output_direction(node1, node2);
    let (direction2, rev_direction2) = output_direction(node2, node3);

    internal_result.succeed_range_pairs(&route1, 0, 2);
    history.apply_internal_result(internal_result.clone());

    assert!(matches!(
        history.get_result(&channel_outpoint1, direction1),
        Some(&TimedResult {
            fail_amount: 0,
            fail_time: 0,
            success_amount: 10,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint2, direction2),
        Some(&TimedResult {
            fail_amount: 0,
            fail_time: 0,
            success_amount: 5,
            ..
        })
    ));

    internal_result.fail_node(&route2, 1);
    assert_eq!(internal_result.pairs.len(), 6);
    history.apply_internal_result(internal_result);

    assert!(matches!(
        history.get_result(&channel_outpoint1, direction1),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint2, direction2),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint1, rev_direction1),
        Some(&TimedResult {
            fail_amount: 0,
            fail_time,
            success_amount: 0,
            ..
        }) if fail_time > 0
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint2, rev_direction2),
        Some(&TimedResult {
            fail_amount: 0,
            fail_time,
            success_amount: 0,
            ..
        }) if fail_time > 0
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint3, direction1),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint4, direction2),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint3, rev_direction1),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            ..
        })
    ));

    assert!(matches!(
        history.get_result(&channel_outpoint4, rev_direction2),
        Some(&TimedResult {
            fail_amount: 0,
            success_amount: 0,
            ..
        })
    ));
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_fail_node_penalizes_unattempted_channels_and_reverse_directions() {
    struct ClearMockedTime;
    impl Drop for ClearMockedTime {
        fn drop(&mut self) {
            crate::clear_mocked_time();
        }
    }
    let _clear_mocked_time = ClearMockedTime;

    let mock = MockHistory::new();
    let mut history = mock.history;
    let node1 = gen_rand_fiber_public_key();
    let node2 = gen_rand_fiber_public_key();
    let node3 = gen_rand_fiber_public_key();
    let node4 = gen_rand_fiber_public_key();
    let node5 = gen_rand_fiber_public_key();
    let ch1 = gen_rand_channel_outpoint();
    let ch2 = gen_rand_channel_outpoint();
    let ch_unattempted = gen_rand_channel_outpoint();
    let ch_one_dir = gen_rand_channel_outpoint();

    // Register an unattempted sibling channel and a single-direction sibling channel on node2.
    history.add_node_channel_map(node2, ch_unattempted.clone());
    history.add_node_channel_map(node4, ch_unattempted.clone());
    history.add_node_channel_map(node2, ch_one_dir.clone());
    history.add_node_channel_map(node5, ch_one_dir.clone());

    let (one_dir_fwd, _one_dir_rev) = output_direction(node2, node5);
    let now = now_timestamp_as_millis_u64();
    history.apply_pair_result(ch_one_dir.clone(), one_dir_fwd, 500, true, now);

    let route = vec![
        SessionRouteNode {
            pubkey: node1,
            amount: 100,
            channel_outpoint: ch1.clone(),
        },
        SessionRouteNode {
            pubkey: node2,
            amount: 90,
            channel_outpoint: ch2.clone(),
        },
        SessionRouteNode {
            pubkey: node3,
            amount: 80,
            channel_outpoint: OutPoint::default(),
        },
    ];

    let mut internal_result = InternalResult::default();
    internal_result.fail_node(&route, 1);
    history.apply_internal_result(internal_result);
    crate::set_mocked_time(now_timestamp_as_millis_u64());

    for (a, b, ch) in [
        (node1, node2, &ch1),
        (node2, node3, &ch2),
        (node2, node4, &ch_unattempted),
        (node2, node5, &ch_one_dir),
    ] {
        for dir in [Direction::Forward, Direction::Backward] {
            assert!(matches!(
                history.get_result(ch, dir),
                Some(&TimedResult {
                    fail_amount: 0,
                    fail_time,
                    success_amount: 0,
                    ..
                }) if fail_time > 0
            ));
        }
        assert_eq!(history.eval_probability(a, b, ch, 100, 1_000), 0.0);
        assert_eq!(history.eval_probability(b, a, ch, 100, 1_000), 0.0);
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_apply_internal_result_fail_node_without_mapped_channels_does_not_panic() {
    let mock = MockHistory::new();
    let mut history = mock.history;

    history.apply_internal_result(InternalResult {
        fail_node: Some(gen_rand_fiber_public_key()),
        ..Default::default()
    });

    assert!(history.inner.is_empty());
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_interval_success_fail() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let result = TimedResult {
        fail_time: 1,
        fail_amount: 2,
        success_time: 3,
        success_amount: 4,
    };

    history.add_result(channel_outpoint.clone(), direction, result);

    history.apply_pair_result(channel_outpoint.clone(), direction, 10, true, 11);
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: 1,
            fail_amount: 11, // amount + 1
            success_time: 11,
            success_amount: 10,
        })
    );

    // time is too short
    history.apply_pair_result(channel_outpoint.clone(), direction, 12, false, 13);
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: 1,
            fail_amount: 11,
            success_time: 11,
            success_amount: 10,
        })
    );

    history.apply_pair_result(channel_outpoint.clone(), direction, 12, false, 61 * 1000);
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: 61 * 1000,
            fail_amount: 12,
            success_time: 11,   // will not update
            success_amount: 10, // will not update
        })
    );

    history.apply_pair_result(channel_outpoint.clone(), direction, 9, false, 61 * 1000 * 2);
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: 61 * 1000 * 2,
            fail_amount: 9,
            success_time: 11,
            success_amount: 8, // amount - 1
        })
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_interval_fuzz_assertion_crash() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let result = TimedResult {
        fail_time: 100,
        fail_amount: 5,
        success_time: 50,
        success_amount: 4,
    };

    history.add_result(channel_outpoint.clone(), direction, result);

    let mut now = 0;
    for _i in 0..10000 {
        let rand_amount = rand::random::<u64>() % 1000 + 1;
        let rand_succ = rand::random::<bool>();
        //eprintln!("rand_amount: {}, rand_succ: {}", rand_amount, rand_succ);
        now += 60_001;
        history.apply_pair_result(
            channel_outpoint.clone(),
            direction,
            rand_amount.into(),
            rand_succ,
            now,
        );
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_interval_fail_zero_after_succ() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let result = TimedResult {
        fail_time: 1,
        fail_amount: 2,
        success_time: 3,
        success_amount: 4,
    };

    history.add_result(channel_outpoint.clone(), direction, result);

    history.apply_pair_result(channel_outpoint.clone(), direction, 0, false, 10);
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: 10,
            fail_amount: 0,
            success_time: 3,
            success_amount: 0, // set to be zero
        })
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_interval_keep_valid_range() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let result = TimedResult {
        fail_time: 1,
        fail_amount: 2,
        success_time: 3,
        success_amount: 4,
    };

    history.add_result(channel_outpoint.clone(), direction, result);

    history.apply_pair_result(channel_outpoint.clone(), direction, 100, true, 10);
    history.apply_pair_result(channel_outpoint.clone(), direction, 102, false, 10 + 6001);
    history.apply_pair_result(channel_outpoint.clone(), direction, 90, true, 10 + 6001 * 2);

    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: 1,
            fail_amount: 101,
            success_time: 12012,
            success_amount: 100
        })
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_probability() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let prob = history.eval_probability(from, target, &channel_outpoint, 10, 100);
    assert_eq!(prob, 1.0);

    let now = now_timestamp_as_millis_u64();
    let result = TimedResult {
        success_time: now,
        success_amount: 5,
        fail_time: now,
        fail_amount: 10,
    };
    history.add_result(channel_outpoint.clone(), direction, result);

    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 1, 10),
        1.0
    );
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 1, 8),
        1.0
    );

    // graph of amount is less than history's success_amount and fail_amount
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 1, 4),
        1.0
    );

    let p1 = history
        .eval_probability(from, target, &channel_outpoint, 5, 9)
        .round_to_2();
    assert!(p1 <= 1.0);

    let p2 = history
        .eval_probability(from, target, &channel_outpoint, 6, 9)
        .round_to_2();
    assert!(p2 <= 0.75);
    assert!(p2 < p1);

    let p3 = history
        .eval_probability(from, target, &channel_outpoint, 7, 9)
        .round_to_2();
    assert!(p3 <= 0.50 && p3 < p2);

    let p4 = history
        .eval_probability(from, target, &channel_outpoint, 8, 9)
        .round_to_2();
    assert!(p4 <= 0.25 && p4 < p3);

    let p1 = history
        .eval_probability(from, target, &channel_outpoint, 5, 10)
        .round_to_2();
    assert!(p1 <= 1.0);

    let p2 = history
        .eval_probability(from, target, &channel_outpoint, 6, 10)
        .round_to_2();
    assert!(p2 <= 0.80 && p2 < p1);

    let p3 = history
        .eval_probability(from, target, &channel_outpoint, 7, 10)
        .round_to_2();
    assert!(p3 <= 0.60 && p3 < p2);

    let p4 = history
        .eval_probability(from, target, &channel_outpoint, 8, 10)
        .round_to_2();
    assert!(p4 <= 0.40 && p4 < p3);

    let p5 = history
        .eval_probability(from, target, &channel_outpoint, 9, 10)
        .round_to_2();
    assert!(p5 <= 0.20 && p5 < p4);

    assert_eq!(
        history
            .eval_probability(from, target, &channel_outpoint, 10, 10)
            .round_to_2(),
        0.0
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_direct_probability() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let prob = history.get_direct_probability(&channel_outpoint, direction);
    assert_eq!(prob, 1.0);

    let result = TimedResult {
        success_time: 3,
        success_amount: 5,
        fail_time: 0,
        fail_amount: 0,
    };
    history.add_result(channel_outpoint.clone(), direction, result);
    assert_eq!(
        history.get_direct_probability(&channel_outpoint, direction),
        1.0
    );

    let result = TimedResult {
        success_time: 3,
        success_amount: 5,
        fail_time: 10,
        fail_amount: 10,
    };
    history.add_result(channel_outpoint.clone(), direction, result);
    let prob = history.get_direct_probability(&channel_outpoint, direction);
    assert_eq!(prob, 1.0);

    let result = TimedResult {
        success_time: 3,
        success_amount: 5,
        fail_time: now_timestamp_as_millis_u64() - 1000 * 20,
        fail_amount: 10,
    };
    history.add_result(channel_outpoint.clone(), direction, result);
    let prob = history.get_direct_probability(&channel_outpoint, direction);
    assert!(prob < 0.02);

    // if the fail_time is more near, the probability will be lower
    let mut prev_prob = 1.0;
    for i in (1..=10000).rev() {
        let result = TimedResult {
            success_time: 3,
            success_amount: 5,
            fail_time: now_timestamp_as_millis_u64() - 1000 * 60 * i,
            fail_amount: 10,
        };
        history.add_result(channel_outpoint.clone(), direction, result);
        let prob = history.get_direct_probability(&channel_outpoint, direction);
        assert!(prob <= prev_prob);
        prev_prob = prob;
    }
    assert!(prev_prob < 0.04);
}

#[test]
// Not supported on wasm: using tracing_subscriber
fn test_history_small_fail_amount_probability() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let prob = history.eval_probability(from, target, &channel_outpoint, 50000000, 100000000);
    assert_eq!(prob, 1.0);

    let result = TimedResult {
        success_time: 3,
        success_amount: 50000000,
        fail_time: now_timestamp_as_millis_u64(),
        fail_amount: 10,
    };
    history.add_result(channel_outpoint.clone(), direction, result);
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 50000000, 100000000),
        0.0
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_channel_probability_range() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let prob = history.eval_probability(from, target, &channel_outpoint, 50000000, 100000000);
    assert_eq!(prob, 1.0);

    let now = now_timestamp_as_millis_u64();
    let result = TimedResult {
        success_time: now,
        success_amount: 10000000,
        fail_time: now,
        fail_amount: 50000000,
    };

    history.add_result(channel_outpoint.clone(), direction, result);

    for amount in (1..10000000).step_by(100000) {
        let prob = history.eval_probability(from, target, &channel_outpoint, amount, 100000000);
        assert_eq!(prob, 1.0);
    }

    let mut prev_prob =
        history.eval_probability(from, target, &channel_outpoint, 10000000, 100000000);
    for amount in (10000005..50000000).step_by(10000) {
        let prob = history.eval_probability(from, target, &channel_outpoint, amount, 100000000);
        assert!(prob < prev_prob);
        prev_prob = prob;
    }

    for amount in (50000001..100000000).step_by(100000) {
        let prob = history.eval_probability(from, target, &channel_outpoint, amount, 100000000);
        assert!(prob < 0.0001);
    }
}

#[test]
// Not supported on wasm: Using std::thread::sleep
fn test_history_eval_probability_range() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let prob = history.eval_probability(from, target, &channel_outpoint, 50000000, 100000000);
    assert_eq!(prob, 1.0);

    let now = now_timestamp_as_millis_u64();
    let result = TimedResult {
        success_time: now,
        success_amount: 10000000,
        fail_time: now,
        fail_amount: 50000000,
    };

    history.add_result(channel_outpoint.clone(), direction, result);
    let prob1 = history.eval_probability(from, target, &channel_outpoint, 50000000, 100000000);
    assert!((0.0..0.001).contains(&prob1));
    let prob2 = history.eval_probability(from, target, &channel_outpoint, 50000000 - 10, 100000000);
    assert!(0.0 < prob2 && prob2 < 0.001);
    assert!(prob2 > prob1);

    let mut prev_prob = prob2;
    for _i in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(1000));
        let prob =
            history.eval_probability(from, target, &channel_outpoint, 50000000 - 10, 100000000);
        assert!(prob >= prev_prob);
        prev_prob = prob;
    }

    history.reset();
    let now = now_timestamp_as_millis_u64();
    let result = TimedResult {
        success_time: now,
        success_amount: 10000000,
        fail_time: now,
        fail_amount: 50000000,
    };
    history.add_result(channel_outpoint.clone(), direction, result);
    prev_prob = 0.0;
    for gap in (10..10000000).step_by(100000) {
        let prob =
            history.eval_probability(from, target, &channel_outpoint, 50000000 - gap, 100000000);
        assert!(prob >= prev_prob);
        prev_prob = prob;
    }

    prev_prob = 0.0;
    let now = now_timestamp_as_millis_u64();
    for time in (60 * 1000..DEFAULT_BIMODAL_DECAY_TIME * 2).step_by(60 * 60 * 1000) {
        history.reset();
        let result = TimedResult {
            success_time: now,
            success_amount: 10000000,
            fail_time: now - time,
            fail_amount: 50000000,
        };
        history.add_result(channel_outpoint.clone(), direction, result);
        let prob =
            history.eval_probability(from, target, &channel_outpoint, 50000000 - 10, 100000000);
        assert!(prob >= prev_prob);
        prev_prob = prob;
    }
    assert!(prev_prob > 0.0 && prev_prob < 0.55);
}

#[test]
// Not supported on wasm: requires filesystem access
fn test_history_load_store() {
    let (store, _dir) = generate_store();
    let mut history = PaymentHistory::new(gen_rand_fiber_public_key(), None, store.clone());
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = OutPoint::default();
    let (direction, _) = output_direction(from, target);

    let result = TimedResult {
        success_time: 3,
        success_amount: 10000000,
        fail_time: 10,
        fail_amount: 50000000,
    };

    history.add_result(channel_outpoint.clone(), direction, result);
    let result = *history.get_result(&channel_outpoint, direction).unwrap();
    history.reset();
    assert_eq!(history.get_result(&channel_outpoint, direction), None);
    history.load_from_store();
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&result)
    );

    history.apply_pair_result(channel_outpoint.clone(), direction, 1, false, 11);
    history.reset();
    history.load_from_store();
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: 11,
            fail_amount: 1,
            success_time: 3,
            success_amount: 0,
        })
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_can_not_send_with_time() {
    use crate::fiber::history::DEFAULT_BIMODAL_DECAY_TIME;

    let mock = MockHistory::new();
    let history = mock.history;
    let now = now_timestamp_as_millis_u64();
    let res = history.cannot_send(90, now, 100);
    assert_eq!(res, 90);

    let before = now - DEFAULT_BIMODAL_DECAY_TIME / 3;
    let res = history.cannot_send(90, before, 100);
    assert_eq!(res, 90);

    let before = now - DEFAULT_BIMODAL_DECAY_TIME;
    let res = history.cannot_send(90, before, 100);
    assert_eq!(res, 100);

    let before = now - DEFAULT_BIMODAL_DECAY_TIME * 3;
    let res = history.cannot_send(90, before, 100);
    assert_eq!(res, 100);
}

#[test]
fn record_payment_fail_with_index_does_not_panic_on_empty_route() {
    let mut result = InternalResult::default();
    let nodes: Vec<SessionRouteNode> = vec![];
    let tlc_err = TlcErr::new(TlcErrorCode::TemporaryChannelFailure);
    let need_retry = result.record_payment_fail(&nodes, tlc_err);
    assert!(!need_retry);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_final_amount_and_expiry_errors_penalize_last_channel() {
    for error_code in [
        TlcErrorCode::FinalIncorrectTlcAmount,
        TlcErrorCode::FinalIncorrectExpiryDelta,
    ] {
        let node_a = gen_rand_fiber_public_key();
        let node_b = gen_rand_fiber_public_key();
        let node_c = gen_rand_fiber_public_key();
        let channel_ab = gen_rand_channel_outpoint();
        let channel_bc = gen_rand_channel_outpoint();
        let route = vec![
            SessionRouteNode {
                pubkey: node_a,
                amount: 1000,
                channel_outpoint: channel_ab.clone(),
            },
            SessionRouteNode {
                pubkey: node_b,
                amount: 900,
                channel_outpoint: channel_bc.clone(),
            },
            SessionRouteNode {
                pubkey: node_c,
                amount: 800,
                channel_outpoint: OutPoint::default(),
            },
        ];

        let mut result = InternalResult::default();
        let need_retry = result.record_payment_fail_at_hop(&route, 2, TlcErr::new(error_code));

        assert!(need_retry);
        assert!(result.fail_node.is_none());
        assert!(result.pairs.iter().any(|((outpoint, _), pair)| {
            outpoint == &channel_bc && !pair.success && pair.amount == 0
        }));
        assert!(result
            .pairs
            .iter()
            .all(|((outpoint, _), pair)| outpoint != &channel_bc || !pair.success));
        assert!(result.pairs.iter().any(|((outpoint, _), pair)| {
            outpoint == &channel_ab && pair.success && pair.amount == 1000
        }));
    }
}

#[test]
fn record_payment_fail_with_index_does_not_panic_on_single_node_route() {
    let mut result = InternalResult::default();
    let nodes = vec![SessionRouteNode {
        pubkey: gen_rand_fiber_public_key(),
        amount: 100,
        channel_outpoint: gen_rand_channel_outpoint(),
    }];
    let tlc_err = TlcErr::new(TlcErrorCode::TemporaryChannelFailure);
    let need_retry = result.record_payment_fail(&nodes, tlc_err);
    assert!(!need_retry);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_amount_zero_failure_recovers_over_time() {
    use crate::fiber::history::DEFAULT_BIMODAL_DECAY_TIME;

    struct ClearMockedTime;
    impl Drop for ClearMockedTime {
        fn drop(&mut self) {
            crate::clear_mocked_time();
        }
    }
    let _clear_mocked_time = ClearMockedTime;

    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = gen_rand_channel_outpoint();
    let (direction, _) = output_direction(from, target);

    let t0 = 1_700_000_000_000_u64;
    crate::set_mocked_time(t0);
    history.apply_pair_result(channel_outpoint.clone(), direction, 0, false, t0);

    // Immediately after an amount-0 failure, probability is 0.0 so retries avoid this hop.
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 1_000_000, u128::MAX),
        0.0
    );

    // Throughout min_fail_relax_interval (60s), probability stays 0.0 so the hop cannot be
    // selected before apply_pair_result will accept a subsequent nonzero failure.
    for elapsed in [10_000_u64, 30_000, 59_999] {
        crate::set_mocked_time(t0 + elapsed);
        assert_eq!(
            history.eval_probability(from, target, &channel_outpoint, 1_000_000, u128::MAX),
            0.0
        );
    }

    // After 1 minute, probability exceeds DEFAULT_MIN_PROBABILITY (0.01) regardless of payment
    // amount or asset decimals (0.01 CKB, 1 CKB, 18-decimal UDT) and capacity (known or u128::MAX).
    crate::set_mocked_time(t0 + 60_000);
    let prob_small =
        history.eval_probability(from, target, &channel_outpoint, 1_000_000, u128::MAX);
    let prob_ckb =
        history.eval_probability(from, target, &channel_outpoint, 100_000_000, 1_000_000_000);
    let prob_udt = history.eval_probability(
        from,
        target,
        &channel_outpoint,
        1_000_000_000_000_000_000,
        u128::MAX,
    );
    assert!(prob_small > 0.01 && prob_small < 0.1);
    assert!((prob_small - prob_ckb).abs() < 1e-12);
    assert!((prob_small - prob_udt).abs() < 1e-12);

    // Boundary checks still hold for invalid amounts/capacities.
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 0, 1_000_000_000),
        0.0
    );
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 1_000_000, 0),
        0.0
    );
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 2_000, 1_000),
        0.0
    );

    // After one decay constant (30 min), probability recovers to ~1 - 1/e (~0.632).
    crate::set_mocked_time(t0 + DEFAULT_BIMODAL_DECAY_TIME);
    let prob_30m = history.eval_probability(from, target, &channel_outpoint, 1_000_000, u128::MAX);
    assert!(prob_30m > 0.6 && prob_30m < 0.65);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_direct_channel_final_amount_and_expiry_errors_do_not_penalize_channel() {
    for error_code in [
        TlcErrorCode::FinalIncorrectTlcAmount,
        TlcErrorCode::FinalIncorrectExpiryDelta,
    ] {
        let mock = MockHistory::new();
        let mut history = mock.history;
        let node_a = gen_rand_fiber_public_key();
        let node_b = gen_rand_fiber_public_key();
        let channel_ab = gen_rand_channel_outpoint();
        let route = vec![
            SessionRouteNode {
                pubkey: node_a,
                amount: 50_000_000,
                channel_outpoint: channel_ab.clone(),
            },
            SessionRouteNode {
                pubkey: node_b,
                amount: 50_000_000,
                channel_outpoint: OutPoint::default(),
            },
        ];

        let mut result = InternalResult::default();
        let need_retry = result.record_payment_fail_at_hop(&route, 1, TlcErr::new(error_code));

        assert!(!need_retry);
        assert!(result.fail_node.is_none());
        assert!(result.pairs.is_empty());

        history.apply_internal_result(result);
        assert_eq!(
            history.eval_probability(node_a, node_b, &channel_ab, 10_000_000, 34_300_000_000),
            1.0
        );
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_direct_channel_other_final_hop_errors_do_not_fail_node() {
    let node_a = gen_rand_fiber_public_key();
    let node_b = gen_rand_fiber_public_key();
    let channel_ab = gen_rand_channel_outpoint();
    let (forward_dir, _) = output_direction(node_a, node_b);
    let route = vec![
        SessionRouteNode {
            pubkey: node_a,
            amount: 50_000_000,
            channel_outpoint: channel_ab.clone(),
        },
        SessionRouteNode {
            pubkey: node_b,
            amount: 50_000_000,
            channel_outpoint: OutPoint::default(),
        },
    ];

    for error_code in [
        TlcErrorCode::TemporaryNodeFailure,
        TlcErrorCode::AmountBelowMinimum,
        TlcErrorCode::InvalidOnionVersion,
        TlcErrorCode::InvalidOnionHmac,
        TlcErrorCode::InvalidOnionKey,
        TlcErrorCode::InvalidOnionPayload,
        TlcErrorCode::InvalidOnionError,
        TlcErrorCode::IncorrectTlcDirection,
        TlcErrorCode::UnknownNextPeer,
        TlcErrorCode::FeeInsufficient,
        TlcErrorCode::IncorrectTlcExpiry,
    ] {
        let mut result = InternalResult::default();
        let need_retry = result.record_payment_fail_at_hop(&route, 1, TlcErr::new(error_code));

        assert!(!need_retry, "unexpected retry for {error_code:?}");
        assert!(
            result.fail_node.is_none(),
            "unexpected fail_node for {error_code:?}"
        );
        assert!(
            result.pairs.is_empty(),
            "unexpected pair penalty for {error_code:?}"
        );
    }

    // TemporaryChannelFailure on a direct channel records only the refused amount, not 0.
    let mock = MockHistory::new();
    let mut history = mock.history;
    let mut result = InternalResult::default();
    let need_retry = result.record_payment_fail_at_hop(
        &route,
        1,
        TlcErr::new(TlcErrorCode::TemporaryChannelFailure),
    );
    assert!(need_retry);
    assert!(result.fail_node.is_none());
    assert_eq!(result.pairs.len(), 1);
    let pair = result
        .pairs
        .get(&(channel_ab.clone(), forward_dir))
        .unwrap();
    assert!(!pair.success);
    assert_eq!(pair.amount, 50_000_000);
    history.apply_internal_result(result);
    assert!(
        history.eval_probability(node_a, node_b, &channel_ab, 10_000_000, 34_300_000_000) > 0.0
    );

    // PermanentChannelFailure / ChannelDisabled penalize only the direct channel, not the peer node.
    for error_code in [
        TlcErrorCode::PermanentChannelFailure,
        TlcErrorCode::ChannelDisabled,
    ] {
        let mut result = InternalResult::default();
        let need_retry = result.record_payment_fail_at_hop(&route, 1, TlcErr::new(error_code));
        assert!(need_retry);
        assert!(result.fail_node.is_none());
        assert!(result.pairs.iter().any(|((outpoint, _), pair)| {
            outpoint == &channel_ab && !pair.success && pair.amount == 0
        }));
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_tlc_slot_limit_does_not_record_liquidity_failure() {
    let source = gen_rand_fiber_public_key();
    let middle = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let first_channel = gen_rand_channel_outpoint();
    let second_channel = gen_rand_channel_outpoint();
    let route = vec![
        SessionRouteNode {
            pubkey: source,
            amount: 50_000_000,
            channel_outpoint: first_channel.clone(),
        },
        SessionRouteNode {
            pubkey: middle,
            amount: 50_000_000,
            channel_outpoint: second_channel.clone(),
        },
        SessionRouteNode {
            pubkey: target,
            amount: 50_000_000,
            channel_outpoint: OutPoint::default(),
        },
    ];

    // An authenticated slot-limit failure can originate at the source, a
    // forwarding node, or the destination. None constrains channel balance.
    for index in 0..route.len() {
        let mut result = InternalResult::default();
        let need_retry = result.record_payment_fail_at_hop(
            &route,
            index,
            TlcErr::new(TlcErrorCode::TlcNumberExceedLimit),
        );
        assert!(
            !need_retry,
            "history must not request an unconditional slot retry at hop {index}"
        );
        assert!(result.fail_node.is_none());
        assert!(result.pairs.is_empty(), "liquidity penalty at hop {index}");
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_success_clears_amount_zero_failure() {
    struct ClearMockedTime;
    impl Drop for ClearMockedTime {
        fn drop(&mut self) {
            crate::clear_mocked_time();
        }
    }
    let _clear_mocked_time = ClearMockedTime;

    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = gen_rand_channel_outpoint();
    let (direction, _) = output_direction(from, target);

    let t0 = 1_700_000_000_000_u64;
    crate::set_mocked_time(t0);
    history.apply_pair_result(channel_outpoint.clone(), direction, 0, false, t0);

    // A later small success proves the channel is reachable again and clears fail_time instead
    // of turning the amount-0 failure into a bogus liquidity ceiling at amount + 1.
    crate::set_mocked_time(t0 + 60_000);
    history.apply_pair_result(
        channel_outpoint.clone(),
        direction,
        1_000_000,
        true,
        t0 + 60_000,
    );
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: 0,
            fail_amount: 0,
            success_time: t0 + 60_000,
            success_amount: 1_000_000,
        })
    );

    // Sending a larger amount immediately afterwards must not be blocked at 0.0.
    let prob_larger =
        history.eval_probability(from, target, &channel_outpoint, 100_000_000, u128::MAX);
    assert!(prob_larger > 0.5);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_nonzero_failure_recorded_after_amount_zero_cooldown() {
    struct ClearMockedTime;
    impl Drop for ClearMockedTime {
        fn drop(&mut self) {
            crate::clear_mocked_time();
        }
    }
    let _clear_mocked_time = ClearMockedTime;

    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = gen_rand_channel_outpoint();
    let (direction, _) = output_direction(from, target);

    let t0 = 1_700_000_000_000_u64;
    crate::set_mocked_time(t0);
    history.apply_pair_result(channel_outpoint.clone(), direction, 0, false, t0);

    // Once min_fail_relax_interval (60s) has elapsed, the hop becomes eligible for probing again.
    let t1 = t0 + 60_000;
    crate::set_mocked_time(t1);
    assert!(history.eval_probability(from, target, &channel_outpoint, 1_000_000, u128::MAX) > 0.01);

    // If that probe hits a nonzero-amount failure (e.g. TemporaryChannelFailure), apply_pair_result
    // must record it rather than dropping it, and probability for that amount must drop back to 0.0.
    history.apply_pair_result(channel_outpoint.clone(), direction, 1_000_000, false, t1);
    assert_eq!(
        history.get_result(&channel_outpoint, direction),
        Some(&TimedResult {
            fail_time: t1,
            fail_amount: 1_000_000,
            success_time: 0,
            success_amount: 0,
        })
    );
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 1_000_000, u128::MAX),
        0.0
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_multihop_final_hop_errors_do_not_fail_target_node() {
    let node_a = gen_rand_fiber_public_key();
    let node_b = gen_rand_fiber_public_key();
    let node_c = gen_rand_fiber_public_key();
    let channel_ab = gen_rand_channel_outpoint();
    let channel_bc = gen_rand_channel_outpoint();
    let (bc_forward, _) = output_direction(node_b, node_c);
    let route = vec![
        SessionRouteNode {
            pubkey: node_a,
            amount: 1000,
            channel_outpoint: channel_ab.clone(),
        },
        SessionRouteNode {
            pubkey: node_b,
            amount: 900,
            channel_outpoint: channel_bc.clone(),
        },
        SessionRouteNode {
            pubkey: node_c,
            amount: 800,
            channel_outpoint: OutPoint::default(),
        },
    ];

    let mut temp_node_result = InternalResult::default();
    let need_retry = temp_node_result.record_payment_fail_at_hop(
        &route,
        2,
        TlcErr::new(TlcErrorCode::TemporaryNodeFailure),
    );
    assert!(!need_retry);
    assert!(temp_node_result.fail_node.is_none());
    assert!(temp_node_result.pairs.is_empty());

    for error_code in [
        TlcErrorCode::TemporaryChannelFailure,
        TlcErrorCode::AmountBelowMinimum,
    ] {
        let mut result = InternalResult::default();
        let need_retry = result.record_payment_fail_at_hop(&route, 2, TlcErr::new(error_code));
        assert!(need_retry);
        assert!(result.fail_node.is_none());
        let bc_pair = result.pairs.get(&(channel_bc.clone(), bc_forward)).unwrap();
        assert!(!bc_pair.success);
        assert_eq!(bc_pair.amount, 800);
        assert!(result.pairs.iter().any(|((outpoint, _), pair)| {
            outpoint == &channel_ab && pair.success && pair.amount == 1000
        }));
    }

    for error_code in [
        TlcErrorCode::PermanentChannelFailure,
        TlcErrorCode::ChannelDisabled,
        TlcErrorCode::InvalidOnionPayload,
        TlcErrorCode::InvalidOnionError,
    ] {
        let mut result = InternalResult::default();
        let need_retry = result.record_payment_fail_at_hop(&route, 2, TlcErr::new(error_code));
        assert!(need_retry);
        assert!(result.fail_node.is_none());
        assert!(result.pairs.iter().any(|((outpoint, _), pair)| {
            outpoint == &channel_bc && !pair.success && pair.amount == 0
        }));
        assert!(result.pairs.iter().any(|((outpoint, _), pair)| {
            outpoint == &channel_ab && pair.success && pair.amount == 1000
        }));
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_direct_temporary_channel_failure_blocks_at_refused_amount_only() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let node_a = gen_rand_fiber_public_key();
    let node_b = gen_rand_fiber_public_key();
    let channel_ab1 = gen_rand_channel_outpoint();
    let channel_ab2 = gen_rand_channel_outpoint();
    let (forward_dir, _) = output_direction(node_a, node_b);
    let now = now_timestamp_as_millis_u64();

    // Pre-seed a sibling direct channel so a buggy fail_node call would visibly penalize it.
    history.apply_pair_result(channel_ab2.clone(), forward_dir, 10_000_000, true, now);
    let before_ab2_entry = history.get_result(&channel_ab2, forward_dir).cloned();
    let before_ab2_prob =
        history.eval_probability(node_a, node_b, &channel_ab2, 50_000_000, 34_300_000_000);

    let route = vec![
        SessionRouteNode {
            pubkey: node_a,
            amount: 50_000_000,
            channel_outpoint: channel_ab1.clone(),
        },
        SessionRouteNode {
            pubkey: node_b,
            amount: 50_000_000,
            channel_outpoint: OutPoint::default(),
        },
    ];

    let mut result = InternalResult::default();
    let need_retry = result.record_payment_fail_at_hop(
        &route,
        1,
        TlcErr::new(TlcErrorCode::TemporaryChannelFailure),
    );
    assert!(need_retry);
    assert!(result.fail_node.is_none());
    history.apply_internal_result(result);

    // Refused amount and larger amounts on AB1 are blocked, while smaller amounts stay routable.
    assert_eq!(
        history.eval_probability(node_a, node_b, &channel_ab1, 50_000_000, 34_300_000_000),
        0.0
    );
    assert_eq!(
        history.eval_probability(node_a, node_b, &channel_ab1, 60_000_000, 34_300_000_000),
        0.0
    );
    assert!(
        history.eval_probability(node_a, node_b, &channel_ab1, 10_000_000, 34_300_000_000) > 0.0
    );

    // Pre-seeded sibling direct channel AB2 remains untouched.
    assert_eq!(
        history.get_result(&channel_ab2, forward_dir),
        before_ab2_entry.as_ref()
    );
    assert_eq!(
        history
            .get_result(&channel_ab2, forward_dir)
            .unwrap()
            .fail_time,
        0
    );
    assert_eq!(
        history.eval_probability(node_a, node_b, &channel_ab2, 50_000_000, 34_300_000_000),
        before_ab2_prob
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_multihop_final_hop_errors_preserve_seeded_sibling_channel() {
    let node_a = gen_rand_fiber_public_key();
    let node_b = gen_rand_fiber_public_key();
    let node_c = gen_rand_fiber_public_key();
    let channel_ab = gen_rand_channel_outpoint();
    let channel_bc1 = gen_rand_channel_outpoint();
    let channel_bc2 = gen_rand_channel_outpoint();
    let (bc_forward, _) = output_direction(node_b, node_c);
    let route = vec![
        SessionRouteNode {
            pubkey: node_a,
            amount: 1_000,
            channel_outpoint: channel_ab.clone(),
        },
        SessionRouteNode {
            pubkey: node_b,
            amount: 900,
            channel_outpoint: channel_bc1.clone(),
        },
        SessionRouteNode {
            pubkey: node_c,
            amount: 800,
            channel_outpoint: OutPoint::default(),
        },
    ];

    let cases = [
        (TlcErrorCode::FinalIncorrectTlcAmount, true, false),
        (TlcErrorCode::FinalIncorrectExpiryDelta, true, false),
        (TlcErrorCode::PermanentChannelFailure, true, false),
        (TlcErrorCode::ChannelDisabled, true, false),
        (TlcErrorCode::InvalidOnionPayload, true, false),
        (TlcErrorCode::InvalidOnionError, true, false),
        (TlcErrorCode::TemporaryChannelFailure, true, true),
        (TlcErrorCode::AmountBelowMinimum, true, true),
        (TlcErrorCode::TemporaryNodeFailure, false, false),
    ];

    for (error_code, blocks_refused, allows_smaller) in cases {
        let mock = MockHistory::new();
        let mut history = mock.history;
        let now = now_timestamp_as_millis_u64();

        // Pre-seed sibling final-hop channel BC2 so fail_node(C) would mark it failed.
        history.apply_pair_result(channel_bc2.clone(), bc_forward, 100, true, now);
        let before_bc2_entry = history.get_result(&channel_bc2, bc_forward).cloned();
        let before_bc2_prob = history.eval_probability(node_b, node_c, &channel_bc2, 800, 10_000);

        let mut result = InternalResult::default();
        result.record_payment_fail_at_hop(&route, 2, TlcErr::new(error_code));
        assert!(
            result.fail_node.is_none(),
            "unexpected fail_node for {error_code:?}"
        );
        history.apply_internal_result(result);

        // Seeded sibling channel BC2 and upstream channel AB must remain unpenalized.
        assert_eq!(
            history.get_result(&channel_bc2, bc_forward),
            before_bc2_entry.as_ref(),
            "sibling BC2 entry changed for {error_code:?}"
        );
        assert_eq!(
            history
                .get_result(&channel_bc2, bc_forward)
                .unwrap()
                .fail_time,
            0,
            "sibling BC2 penalized for {error_code:?}"
        );
        assert_eq!(
            history.eval_probability(node_b, node_c, &channel_bc2, 800, 10_000),
            before_bc2_prob,
            "sibling BC2 probability changed for {error_code:?}"
        );
        assert_eq!(
            history.eval_probability(node_a, node_b, &channel_ab, 1_000, 10_000),
            1.0,
            "upstream AB penalized for {error_code:?}"
        );

        let bc1_refused_prob = history.eval_probability(node_b, node_c, &channel_bc1, 800, 10_000);
        let bc1_smaller_prob = history.eval_probability(node_b, node_c, &channel_bc1, 400, 10_000);
        if blocks_refused {
            assert_eq!(
                bc1_refused_prob, 0.0,
                "BC1 refused amount should be blocked for {error_code:?}"
            );
            if allows_smaller {
                assert!(
                    bc1_smaller_prob > 0.0,
                    "BC1 smaller amount should stay routable for {error_code:?}"
                );
            } else {
                assert_eq!(
                    bc1_smaller_prob, 0.0,
                    "BC1 should be fully penalized for {error_code:?}"
                );
            }
        } else {
            assert_eq!(
                bc1_refused_prob, 1.0,
                "BC1 should remain unpenalized for {error_code:?}"
            );
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_fail_node_persists_all_channel_directions_in_single_batch_commit() {
    use crate::fiber::graph::NetworkGraphStateStore;
    use crate::fiber::payment::PaymentSession;
    use crate::fiber_types::PaymentSessionKey;
    use crate::store::Store;
    use fiber_types::{Attempt, Hash256, PaymentStatus};
    use std::collections::HashSet;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[derive(Clone)]
    struct CountingHistoryStore {
        inner: Store,
        single_writes: Arc<AtomicUsize>,
        batch_commits: Arc<AtomicUsize>,
        batch_items: Arc<AtomicUsize>,
    }

    impl NetworkGraphStateStore for CountingHistoryStore {
        fn get_payment_session(
            &self,
            payment_hash: impl Into<PaymentSessionKey>,
        ) -> Option<PaymentSession> {
            self.inner.get_payment_session(payment_hash)
        }
        fn get_persisted_payment_status(
            &self,
            payment_hash: impl Into<PaymentSessionKey>,
        ) -> Option<PaymentStatus> {
            self.inner.get_persisted_payment_status(payment_hash)
        }
        fn get_all_payment_sessions(&self) -> Vec<PaymentSession> {
            self.inner.get_all_payment_sessions()
        }
        fn get_payment_hashes_with_channel_index(&self) -> HashSet<Hash256> {
            self.inner.get_payment_hashes_with_channel_index()
        }
        fn reconcile_attempts_channel_index(&self) -> HashSet<PaymentSessionKey> {
            self.inner.reconcile_attempts_channel_index()
        }
        fn insert_payment_session(&self, session: PaymentSession) {
            self.inner.insert_payment_session(session)
        }
        fn publish_payment_result(&self, payment_hash: impl Into<PaymentSessionKey>) {
            self.inner.publish_payment_result(payment_hash)
        }
        fn get_payment_sessions_with_status(&self, status: PaymentStatus) -> Vec<PaymentSession> {
            self.inner.get_payment_sessions_with_status(status)
        }
        fn scan_payment_sessions_by_created_at(
            &self,
            scan_limit: usize,
            result_limit: usize,
            created_at_start: Option<u64>,
            created_at_end: Option<u64>,
            after: Option<(u64, Hash256)>,
            descending: bool,
            statuses: Option<&HashSet<PaymentStatus>>,
        ) -> (Vec<PaymentSession>, Option<(u64, Hash256)>, bool) {
            self.inner.scan_payment_sessions_by_created_at(
                scan_limit,
                result_limit,
                created_at_start,
                created_at_end,
                after,
                descending,
                statuses,
            )
        }
        fn insert_payment_history_result(
            &mut self,
            channel_outpoint: OutPoint,
            direction: Direction,
            result: TimedResult,
        ) {
            self.single_writes.fetch_add(1, Ordering::Relaxed);
            self.inner
                .insert_payment_history_result(channel_outpoint, direction, result);
        }
        fn insert_payment_history_results(
            &mut self,
            results: Vec<(OutPoint, Direction, TimedResult)>,
        ) {
            self.batch_commits.fetch_add(1, Ordering::Relaxed);
            self.batch_items.fetch_add(results.len(), Ordering::Relaxed);
            self.inner.insert_payment_history_results(results);
        }
        fn remove_channel_history(&mut self, channel_outpoint: &OutPoint) {
            self.inner.remove_channel_history(channel_outpoint)
        }
        fn get_payment_history_results(&self) -> Vec<(OutPoint, Direction, TimedResult)> {
            self.inner.get_payment_history_results()
        }
        fn get_attempt(
            &self,
            payment_hash: impl Into<PaymentSessionKey>,
            attempt_id: u64,
        ) -> Option<Attempt> {
            self.inner.get_attempt(payment_hash, attempt_id)
        }
        fn insert_attempt(&self, attempt: Attempt) {
            self.inner.insert_attempt(attempt)
        }
        fn get_attempts(&self, payment_hash: impl Into<PaymentSessionKey>) -> Vec<Attempt> {
            self.inner.get_attempts(payment_hash)
        }
        fn delete_attempts(&self, payment_hash: impl Into<PaymentSessionKey>) {
            self.inner.delete_attempts(payment_hash)
        }
        fn delete_unsettled_attempts(&self, payment_hash: impl Into<PaymentSessionKey>) {
            self.inner.delete_unsettled_attempts(payment_hash)
        }
        fn clear_attempts_channel_index(&self, payment_hash: impl Into<PaymentSessionKey>) {
            self.inner.clear_attempts_channel_index(payment_hash)
        }
        fn get_pending_attempts_by_channel_outpoint(
            &self,
            channel_outpoint: &OutPoint,
        ) -> Vec<Attempt> {
            self.inner
                .get_pending_attempts_by_channel_outpoint(channel_outpoint)
        }
    }

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let single_writes = Arc::new(AtomicUsize::new(0));
    let batch_commits = Arc::new(AtomicUsize::new(0));
    let batch_items = Arc::new(AtomicUsize::new(0));
    let counting = CountingHistoryStore {
        inner: store.clone(),
        single_writes: Arc::clone(&single_writes),
        batch_commits: Arc::clone(&batch_commits),
        batch_items: Arc::clone(&batch_items),
    };

    let source = gen_rand_fiber_public_key();
    let fail_node = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let ch1 = gen_rand_channel_outpoint();
    let ch2 = gen_rand_channel_outpoint();
    let ch3 = gen_rand_channel_outpoint();

    let mut history = PaymentHistory::new(source, None, counting);
    history.add_node_channel_map(fail_node, ch1.clone());
    history.add_node_channel_map(fail_node, ch2.clone());
    history.add_node_channel_map(fail_node, ch3.clone());

    let route = vec![
        SessionRouteNode {
            pubkey: source,
            amount: 1_000,
            channel_outpoint: ch1.clone(),
        },
        SessionRouteNode {
            pubkey: fail_node,
            amount: 900,
            channel_outpoint: ch2.clone(),
        },
        SessionRouteNode {
            pubkey: target,
            amount: 800,
            channel_outpoint: OutPoint::default(),
        },
    ];
    let mut result = InternalResult::default();
    result.record_payment_fail_at_hop(&route, 1, TlcErr::new(TlcErrorCode::PermanentNodeFailure));
    assert_eq!(result.fail_node, Some(fail_node));

    history.apply_internal_result(result);

    assert_eq!(
        single_writes.load(Ordering::Relaxed),
        0,
        "apply_internal_result must not commit per-channel/per-direction"
    );
    assert_eq!(
        batch_commits.load(Ordering::Relaxed),
        1,
        "all fail_node channel directions must be persisted in a single batch commit"
    );
    assert_eq!(
        batch_items.load(Ordering::Relaxed),
        6,
        "all 3 mapped channels x 2 directions must be persisted in the single batch"
    );

    // Reload from underlying Store to verify every directional penalty persisted with shared timestamp.
    let reloaded = PaymentHistory::new(source, None, store);
    let expected_time = reloaded
        .get_result(&ch1, Direction::Forward)
        .expect("ch1 forward persisted")
        .fail_time;
    assert_ne!(expected_time, 0);
    for ch in [&ch1, &ch2, &ch3] {
        for dir in [Direction::Forward, Direction::Backward] {
            let entry = reloaded
                .get_result(ch, dir)
                .expect("directional penalty persisted");
            assert_eq!(entry.fail_amount, 0);
            assert_eq!(entry.fail_time, expected_time);
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_large_ckb_channel_probability_no_underflow() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = gen_rand_channel_outpoint();
    let (direction, _) = output_direction(from, target);

    let ckb = 100_000_000_u128;
    let capacity = 20_000 * ckb;
    let now = now_timestamp_as_millis_u64();
    history.add_result(
        channel_outpoint.clone(),
        direction,
        TimedResult {
            success_time: now,
            success_amount: 6_000 * ckb,
            fail_time: now,
            fail_amount: 10_000 * ckb,
        },
    );

    // Amounts <= success_amount must always return 1.0 even when capacity >> bimodal_scale_msat.
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, ckb, capacity),
        1.0
    );
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 6_000 * ckb, capacity),
        1.0
    );

    // Interior amounts must stay finite, > DEFAULT_MIN_PROBABILITY (0.01), and strictly decreasing.
    let p_7k = history.eval_probability(from, target, &channel_outpoint, 7_000 * ckb, capacity);
    let p_8k = history.eval_probability(from, target, &channel_outpoint, 8_000 * ckb, capacity);
    let p_9k = history.eval_probability(from, target, &channel_outpoint, 9_000 * ckb, capacity);
    assert!(p_7k.is_finite() && p_8k.is_finite() && p_9k.is_finite());
    assert!(p_7k < 1.0 && p_7k > p_8k && p_8k > p_9k && p_9k > 0.01);

    // Amounts >= fail_amount must return 0.0.
    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 10_000 * ckb, capacity),
        0.0
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_udt_18_decimals_probability_no_underflow() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = gen_rand_channel_outpoint();
    let (direction, _) = output_direction(from, target);

    let unit = 10_u128.pow(18);
    let capacity = 100 * unit;
    let now = now_timestamp_as_millis_u64();
    history.apply_pair_result(channel_outpoint.clone(), direction, 50 * unit, false, now);

    // A single failure at 50 tokens must not blacklist normal smaller amounts via f64 underflow.
    let p_1 = history.eval_probability(from, target, &channel_outpoint, unit, capacity);
    let p_10 = history.eval_probability(from, target, &channel_outpoint, 10 * unit, capacity);
    let p_25 = history.eval_probability(from, target, &channel_outpoint, 25 * unit, capacity);
    let p_40 = history.eval_probability(from, target, &channel_outpoint, 40 * unit, capacity);
    assert!(p_1.is_finite() && p_10.is_finite() && p_25.is_finite() && p_40.is_finite());
    assert!(p_1 < 1.0 && p_1 > p_10 && p_10 > p_25 && p_25 > p_40 && p_40 > 0.01);

    assert_eq!(
        history.eval_probability(from, target, &channel_outpoint, 50 * unit, capacity),
        0.0
    );
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_history_unknown_capacity_hop_hint_probability_after_failure() {
    let mock = MockHistory::new();
    let mut history = mock.history;
    let from = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let channel_outpoint = gen_rand_channel_outpoint();
    let (direction, _) = output_direction(from, target);

    // Hop hints use capacity = u128::MAX in graph search.
    let capacity = u128::MAX;
    let now = now_timestamp_as_millis_u64();

    // 18-decimal UDT failure on unknown-capacity hop hint.
    let unit = 10_u128.pow(18);
    history.apply_pair_result(channel_outpoint.clone(), direction, 50 * unit, false, now);
    let p_10 = history.eval_probability(from, target, &channel_outpoint, 10 * unit, capacity);
    let p_25 = history.eval_probability(from, target, &channel_outpoint, 25 * unit, capacity);
    let p_40 = history.eval_probability(from, target, &channel_outpoint, 40 * unit, capacity);
    assert!((p_10 - 0.8).abs() < 1e-6, "expected ~0.8, got {p_10}");
    assert!((p_25 - 0.5).abs() < 1e-6, "expected ~0.5, got {p_25}");
    assert!((p_40 - 0.2).abs() < 1e-6, "expected ~0.2, got {p_40}");
    assert!(p_10 > p_25 && p_25 > p_40);

    // CKB failure (5 CKB) on unknown-capacity hop hint.
    history.reset();
    history.apply_pair_result(channel_outpoint.clone(), direction, 500_000_000, false, now);
    let p_1c = history.eval_probability(from, target, &channel_outpoint, 100_000_000, capacity);
    let p_2_5c = history.eval_probability(from, target, &channel_outpoint, 250_000_000, capacity);
    let p_4c = history.eval_probability(from, target, &channel_outpoint, 400_000_000, capacity);
    assert!((p_1c - 0.8).abs() < 1e-6, "expected ~0.8, got {p_1c}");
    assert!((p_2_5c - 0.5).abs() < 1e-6, "expected ~0.5, got {p_2_5c}");
    assert!((p_4c - 0.2).abs() < 1e-6, "expected ~0.2, got {p_4c}");
    assert!(p_1c > p_2_5c && p_2_5c > p_4c);

    // Extreme bounds near u128::MAX must not lose precision via f64 subtraction.
    let prob_near_max =
        history.get_channel_probability(capacity, u128::MAX - 10, u128::MAX, u128::MAX - 5);
    assert!(
        prob_near_max.is_finite() && (prob_near_max - 0.5).abs() < 1e-6,
        "expected ~0.5, got {prob_near_max}"
    );
}
