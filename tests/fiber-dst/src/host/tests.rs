use std::collections::BTreeMap;

use fnn::fiber::types::{AddTlc, FiberChannelMessage, FiberMessage, RemoveTlc, TxAbort};
use fnn::fiber::Hash256;
use fnn::fiber_types::{HashAlgorithm, RemoveTlcFulfill, RemoveTlcReason};

use crate::prng::SimPrng;

use super::{
    asymmetric_partition, heal_asymmetric_partition, record_and_replay_frame, FrameReplayBuffer,
    InjectedWireAction, LinkControl, FRAME_REPLAY_CAPACITY,
};

fn sample_add_tlc(tlc_id: u64) -> FiberMessage {
    FiberMessage::add_tlc(AddTlc {
        channel_id: Hash256::from([0x11; 32]),
        tlc_id,
        amount: 10_000 + u128::from(tlc_id),
        payment_hash: Hash256::from([(tlc_id & 0xff) as u8; 32]),
        expiry: 1_700_000_000_000 + tlc_id,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
    })
}

fn sample_remove_tlc(tlc_id: u64) -> FiberMessage {
    FiberMessage::remove_tlc(RemoveTlc {
        channel_id: Hash256::from([0x22; 32]),
        tlc_id,
        reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
            payment_preimage: Hash256::from([(tlc_id & 0xff) as u8; 32]),
        }),
    })
}

fn sample_tx_abort(tag: u8) -> FiberMessage {
    FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxAbort(TxAbort {
        channel_id: Hash256::from([tag; 32]),
        message: vec![b'a', b'b', tag],
    }))
}

#[test]
fn asymmetric_partition_drops_one_direction_and_heals_cleanly() {
    let mut links = BTreeMap::new();
    links.insert((0, 1), LinkControl::default());
    links.insert((1, 0), LinkControl::default());

    assert!(!links[&(0, 1)].is_asymmetric_partitioned());
    assert!(!links[&(1, 0)].is_asymmetric_partitioned());
    assert!(!links[&(0, 1)].should_asymmetric_drop());
    assert!(!links[&(1, 0)].should_asymmetric_drop());

    // Partition A -> B strictly while leaving B -> A completely open.
    assert!(asymmetric_partition(&links, 0, 1));
    assert!(links[&(0, 1)].is_asymmetric_partitioned());
    assert!(!links[&(1, 0)].is_asymmetric_partitioned());

    for _ in 0..5 {
        assert!(
            links[&(0, 1)].should_asymmetric_drop(),
            "A -> B must drop all frames during asymmetric partition"
        );
        assert!(
            !links[&(1, 0)].should_asymmetric_drop(),
            "B -> A must remain completely deliverable during A -> B asymmetric partition"
        );
    }
    assert_eq!(links[&(0, 1)].asymmetric_dropped_frames(), 5);
    assert_eq!(links[&(1, 0)].asymmetric_dropped_frames(), 0);

    // Heal A -> B and verify bidirectional delivery is restored.
    assert!(heal_asymmetric_partition(&links, 0, 1));
    assert!(!links[&(0, 1)].is_asymmetric_partitioned());
    assert!(!links[&(0, 1)].should_asymmetric_drop());
    assert!(!links[&(1, 0)].should_asymmetric_drop());
    assert_eq!(links[&(0, 1)].asymmetric_dropped_frames(), 5);

    // Reverse direction check: partition B -> A while A -> B remains open.
    assert!(asymmetric_partition(&links, 1, 0));
    assert!(!links[&(0, 1)].should_asymmetric_drop());
    assert!(links[&(1, 0)].should_asymmetric_drop());
    assert_eq!(links[&(1, 0)].asymmetric_dropped_frames(), 1);
    assert!(heal_asymmetric_partition(&links, 1, 0));
    assert!(!links[&(1, 0)].should_asymmetric_drop());
}

#[test]
fn frame_replay_buffer_is_bounded_and_replays_deterministically() {
    let mut ring = FrameReplayBuffer::default();
    assert!(ring.is_empty());

    // Push more than FRAME_REPLAY_CAPACITY distinct frames and verify O(1) FIFO bounding.
    let total = FRAME_REPLAY_CAPACITY + 12;
    for i in 0..total {
        let msg = match i % 3 {
            0 => sample_add_tlc(i as u64),
            1 => sample_remove_tlc(i as u64),
            _ => sample_tx_abort(i as u8),
        };
        ring.record(msg.to_molecule_bytes().to_vec());
    }
    assert_eq!(ring.len(), FRAME_REPLAY_CAPACITY);

    // Identical seeds select the exact same historical frame bytes.
    let mut p1 = SimPrng::from_seed(0xDEC0_DE42);
    let mut p2 = SimPrng::from_seed(0xDEC0_DE42);
    for _ in 0..16 {
        assert_eq!(ring.select_frame(&mut p1), ring.select_frame(&mut p2));
    }

    // End-to-end LinkControl `record_and_replay_frame` enqueues the exact decoded FiberMessage.
    let mut links_a = BTreeMap::new();
    links_a.insert((0, 1), LinkControl::default());
    let mut links_b = BTreeMap::new();
    links_b.insert((0, 1), LinkControl::default());

    for i in 0..8u64 {
        let msg = if i % 2 == 0 {
            sample_add_tlc(i)
        } else {
            sample_remove_tlc(i)
        };
        let bytes = msg.to_molecule_bytes();
        links_a[&(0, 1)].record_protocol_frame(&bytes);
        links_b[&(0, 1)].record_protocol_frame(&bytes);
    }
    assert_eq!(links_a[&(0, 1)].recorded_frame_count(), 8);

    let extra = sample_tx_abort(99).to_molecule_bytes();
    let mut rng_a = SimPrng::from_seed(777);
    let mut rng_b = SimPrng::from_seed(777);
    let replayed_a =
        record_and_replay_frame(&links_a, 0, 1, Some(&extra), &mut rng_a).expect("replayed frame");
    let replayed_b =
        record_and_replay_frame(&links_b, 0, 1, Some(&extra), &mut rng_b).expect("replayed frame");

    let replayed_a_bytes = replayed_a.to_molecule_bytes();
    assert_eq!(
        replayed_a_bytes,
        replayed_b.to_molecule_bytes(),
        "frame replay must be bit-for-bit deterministic for identical seeds"
    );
    assert_eq!(links_a[&(0, 1)].replayed_frames(), 1);
    assert_eq!(links_a[&(0, 1)].recorded_frame_count(), 9);

    let queued = links_a[&(0, 1)]
        .pop_wire_action()
        .expect("replayed frame queued for wire injection");
    match queued {
        InjectedWireAction::SendFrame(msg) => {
            assert_eq!(msg.to_molecule_bytes(), replayed_a_bytes);
        }
        other => panic!("expected SendFrame action, got {other:?}"),
    }
}
