use fnn::fiber::{ChannelState, Hash256, PaymentStatus};
use fnn::fiber_types::CloseFlags;
use fnn::invoice::CkbInvoiceStatus;

use super::{
    is_legal_channel_transition, is_legal_invoice_transition, is_legal_payment_transition,
    ShadowModel,
};

#[test]
fn shadow_model_accepts_legal_progressions_and_catches_transient_illegal_regressions() {
    let mut shadow = ShadowModel::default();
    let ch = Hash256::from([0x11; 32]);
    let ph = Hash256::from([0x22; 32]);

    // Legal channel progression: Ready -> Closed(UNCOOPERATIVE_LOCAL | WAITING) -> Closed(UNCOOPERATIVE_LOCAL)
    shadow
        .observe_channel(0, ch, ChannelState::ChannelReady)
        .unwrap();
    shadow
        .observe_channel(
            0,
            ch,
            ChannelState::Closed(
                CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
            ),
        )
        .unwrap();
    shadow
        .observe_channel(0, ch, ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL))
        .unwrap();

    // Sabotage Proof #1 analog: illegal backward regression Closed -> ChannelReady MUST fail
    // immediately even if a subsequent step would self-heal back to Closed.
    let err = shadow
        .observe_channel(0, ch, ChannelState::ChannelReady)
        .unwrap_err();
    assert!(err.to_string().contains("illegal ChannelState transition"));

    // Legal payment progression: Created -> Inflight -> Success; illegal regression Success -> Inflight
    shadow
        .observe_payment(0, ph, PaymentStatus::Created)
        .unwrap();
    shadow
        .observe_payment(0, ph, PaymentStatus::Inflight)
        .unwrap();
    shadow
        .observe_payment(0, ph, PaymentStatus::Success)
        .unwrap();
    let err = shadow
        .observe_payment(0, ph, PaymentStatus::Inflight)
        .unwrap_err();
    assert!(err.to_string().contains("illegal PaymentStatus transition"));

    // Legal invoice progression: Open -> Received -> Paid; illegal regression Paid -> Open
    shadow
        .observe_invoice(1, ph, CkbInvoiceStatus::Open)
        .unwrap();
    shadow
        .observe_invoice(1, ph, CkbInvoiceStatus::Received)
        .unwrap();
    shadow
        .observe_invoice(1, ph, CkbInvoiceStatus::Paid)
        .unwrap();
    let err = shadow
        .observe_invoice(1, ph, CkbInvoiceStatus::Open)
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("illegal CkbInvoiceStatus transition"));
    assert!(shadow.transitions_checked() >= 12);
}

#[test]
fn transition_predicates_reject_all_backward_edges() {
    use fnn::fiber_types::{
        AwaitingChannelReadyFlags, AwaitingTxSignaturesFlags, CollaboratingFundingTxFlags,
        NegotiatingFundingFlags, ShuttingDownFlags, SigningCommitmentFlags,
    };

    // Legal same-variant opening flag transitions & ShuttingDown -> Stale
    assert!(is_legal_channel_transition(
        ChannelState::NegotiatingFunding(NegotiatingFundingFlags::OUR_INIT_SENT),
        ChannelState::NegotiatingFunding(NegotiatingFundingFlags::THEIR_INIT_SENT),
    ));
    assert!(is_legal_channel_transition(
        ChannelState::CollaboratingFundingTx(
            CollaboratingFundingTxFlags::AWAITING_REMOTE_TX_COLLABORATION_MSG
        ),
        ChannelState::CollaboratingFundingTx(
            CollaboratingFundingTxFlags::PREPARING_LOCAL_TX_COLLABORATION_MSG
        ),
    ));
    assert!(is_legal_channel_transition(
        ChannelState::SigningCommitment(SigningCommitmentFlags::OUR_COMMITMENT_SIGNED_SENT),
        ChannelState::SigningCommitment(SigningCommitmentFlags::COMMITMENT_SIGNED_SENT),
    ));
    assert!(is_legal_channel_transition(
        ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::OUR_TX_SIGNATURES_SENT),
        ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::TX_SIGNATURES_SENT),
    ));
    assert!(is_legal_channel_transition(
        ChannelState::AwaitingChannelReady(AwaitingChannelReadyFlags::OUR_CHANNEL_READY),
        ChannelState::AwaitingChannelReady(AwaitingChannelReadyFlags::CHANNEL_READY),
    ));
    assert!(is_legal_channel_transition(
        ChannelState::ShuttingDown(ShuttingDownFlags::empty()),
        ChannelState::Stale,
    ));

    // Closed -> Closed strict close-class preservation & forward-only settlement flags
    assert!(is_legal_channel_transition(
        ChannelState::Closed(
            CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::WAITING_ONCHAIN_SETTLEMENT
        ),
        ChannelState::Closed(
            CloseFlags::UNCOOPERATIVE_LOCAL
                | CloseFlags::WAITING_ONCHAIN_SETTLEMENT
                | CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED
        ),
    ));
    assert!(is_legal_channel_transition(
        ChannelState::Closed(
            CloseFlags::UNCOOPERATIVE_LOCAL
                | CloseFlags::WAITING_ONCHAIN_SETTLEMENT
                | CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED
        ),
        ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL),
    ));
    assert!(!is_legal_channel_transition(
        ChannelState::Closed(
            CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::WAITING_ONCHAIN_SETTLEMENT
        ),
        ChannelState::Closed(CloseFlags::COOPERATIVE),
    ));
    // Unsettled competing-reorg may switch between UNCOOPERATIVE_LOCAL and UNCOOPERATIVE_REMOTE
    // (including settling before the next sample), while already-settled close classes are frozen.
    assert!(is_legal_channel_transition(
        ChannelState::Closed(
            CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT
        ),
        ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL),
    ));
    assert!(!is_legal_channel_transition(
        ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL),
        ChannelState::Closed(CloseFlags::UNCOOPERATIVE_REMOTE),
    ));
    assert!(!is_legal_channel_transition(
        ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL),
        ChannelState::Closed(
            CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::WAITING_ONCHAIN_SETTLEMENT
        ),
    ));
    assert!(!is_legal_channel_transition(
        ChannelState::Closed(CloseFlags::COOPERATIVE),
        ChannelState::ChannelReady
    ));
    assert!(!is_legal_channel_transition(
        ChannelState::Closed(CloseFlags::COOPERATIVE),
        ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL)
    ));
    assert!(!is_legal_channel_transition(
        ChannelState::Stale,
        ChannelState::ChannelReady
    ));

    // Payment transitions: inter-attempt retry (`Inflight -> Created`) & Failed retry/on-chain
    // settle are legal; `Success` is strictly terminal.
    assert!(is_legal_payment_transition(
        PaymentStatus::Inflight,
        PaymentStatus::Created
    ));
    assert!(is_legal_payment_transition(
        PaymentStatus::Failed,
        PaymentStatus::Created
    ));
    assert!(is_legal_payment_transition(
        PaymentStatus::Failed,
        PaymentStatus::Success
    ));
    assert!(!is_legal_payment_transition(
        PaymentStatus::Success,
        PaymentStatus::Failed
    ));
    assert!(!is_legal_payment_transition(
        PaymentStatus::Success,
        PaymentStatus::Created
    ));
    assert!(!is_legal_payment_transition(
        PaymentStatus::Success,
        PaymentStatus::Inflight
    ));

    // Invoice transitions: Expired -> Cancelled/Paid legal; Paid/Cancelled terminal; Received !-> Open
    assert!(is_legal_invoice_transition(
        CkbInvoiceStatus::Expired,
        CkbInvoiceStatus::Cancelled
    ));
    assert!(is_legal_invoice_transition(
        CkbInvoiceStatus::Expired,
        CkbInvoiceStatus::Paid
    ));
    assert!(!is_legal_invoice_transition(
        CkbInvoiceStatus::Expired,
        CkbInvoiceStatus::Open
    ));
    assert!(!is_legal_invoice_transition(
        CkbInvoiceStatus::Cancelled,
        CkbInvoiceStatus::Paid
    ));
    assert!(!is_legal_invoice_transition(
        CkbInvoiceStatus::Paid,
        CkbInvoiceStatus::Cancelled
    ));
    assert!(!is_legal_invoice_transition(
        CkbInvoiceStatus::Received,
        CkbInvoiceStatus::Open
    ));
}

#[test]
fn partial_core_liveness_distinguishes_expected_non_core_loss_from_core_blockers() {
    use crate::oracle::{CoreMask, PendingReason};
    use std::collections::BTreeSet;

    let mut mask = CoreMask {
        core_nodes: BTreeSet::from([0, 1, 2]),
        ..Default::default()
    };
    mask.dead_non_core.insert(3);
    mask.partitioned_non_core.insert(4);
    assert!(mask.is_core(1));
    assert!(mask.is_dead_non_core(3));
    assert!(mask.is_partitioned_non_core(4));

    let expected_dead = PendingReason::NonCorePeerDead {
        channel: Hash256::from([0x01; 32]),
        core_node: 0,
        dead_peer: 3,
    };
    let expected_part = PendingReason::NonCorePeerPartitioned {
        channel: Hash256::from([0x02; 32]),
        core_node: 1,
        partitioned_peer: 4,
    };
    let fatal_wt = PendingReason::CoreWatchtowerStalled {
        node: 0,
        channel: Hash256::from([0x03; 32]),
        detail: "force-close touching dead non-core peer still WAITING_ONCHAIN_SETTLEMENT"
            .to_owned(),
    };
    let fatal_pay = PendingReason::CorePaymentStuck {
        payer: 0,
        payment_hash: Hash256::from([0x04; 32]),
        status: Some(PaymentStatus::Inflight),
    };
    assert!(!expected_dead.is_core_blocker());
    assert!(!expected_part.is_core_blocker());
    assert!(fatal_wt.is_core_blocker());
    assert!(fatal_pay.is_core_blocker());
}
