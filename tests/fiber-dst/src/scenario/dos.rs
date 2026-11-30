use anyhow::{ensure, Context, Result};
use ckb_types::core::EpochNumberWithFraction;
use fiber_json_types::{
    ListChannelsParams, ListLspTenantsResult, LspPaymentDelivery as JsonLspPaymentDelivery,
    LspServiceStatus, LspTenantRuntimeStatus, LspTenantStatus, RevokeLspTenantTokensResult,
};
use fnn::fiber::channel::{
    DEFAULT_COMMITMENT_FEE_RATE, DEFAULT_FEE_RATE, MAX_TLC_NUMBER_IN_FLIGHT,
    MIN_COMMITMENT_DELAY_EPOCHS,
};
use fnn::fiber::network::get_chain_hash;
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::types::{
    AddTlc, BroadcastMessageWithTimestamp, ChannelReadyV2, CommitmentSignedV2, FiberMessage,
    OpenChannelV2, RevokeAndAckV2,
};
use fnn::fiber::{ChannelConnectivityState, ChannelState, FiberActorCommand, PaymentStatus};
use fnn::fiber_types::{
    AnnouncedNodeName, ChannelFlags, FeatureVector, Hash256, HashAlgorithm, NodeAnnouncement,
    Privkey, UdtCfgInfos,
};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use fnn::lsp::{LspPaymentDelivery, LspPaymentDeliveryStatus, LspPaymentDeliveryStore, TenantId};
use fnn::store::NodeNamespace;
use secp256k1::SECP256K1;
use serde_json::json;

use crate::host::{FrameKindFilter, FrameMatcher, InjectedWireAction, NAMES};
use crate::lsp::{RpcFloodKind, RpcFloodReport, RpcFloodSpec, WalletCommand, WALLET_HOSTS};
use crate::oracle::{ConsistencyOracle, Endpoint, LivenessOracle, ResourceLimits};

use super::faults::Fault;
use super::funding::OpeningFault;
use super::{receive, Driver, FUNDING_AMOUNT};

const TENANT_FUNDING_AMOUNT: u128 = 50_000 * 100_000_000;
const P2P_OVERSIZED_FRAME_LEN: u32 =
    (fnn::fiber::network::MAX_SERVICE_PROTOCOAL_DATA_SIZE as u32) + 128;
const LSP_OVERSIZED_BODY_LEN: usize = (10 * 1024 * 1024) + 1024;
const LSP_OVERSIZED_BATCH_COUNT: usize = 33;
const SIBLING_PAYMENT_STEP_BOUND: u64 = 1_500;
const OPEN_CHANNEL_FLOOD_COUNT: usize = 25;
const OPEN_CHANNEL_PER_PEER_CAP: usize = 20;
const GOSSIP_BURST_COUNT: usize = 64;
const BUFFER_FLOOD_INVOICES: usize = 8;
const PEER_BAN_DURATION_MS: u64 = 10 * 60 * 1000;

impl Driver {
    /// Exercise P2P frame/DoS floods (oversized/malformed raw frames, duplicate & invalid
    /// semantic frames, `OpenChannelV2` cap flood, and gossip burst) while verifying victim
    /// hub liveness, sibling non-starvation, and deterministic resource bounds.
    pub(super) fn peer_protocol_dos_and_flood(&mut self) -> Result<()> {
        if let Some(towers) = &self.runtime.watchtowers {
            for tower in towers {
                tower.enabled.send_replace(true);
            }
        }

        // Victim hub (1) initiates both channels so its `Slot::pending_channels` starts at 0
        // before Attack 3 floods inbound `OpenChannelV2` frames from attacker (0).
        let att_edge = self.public_edge(1, 0, FUNDING_AMOUNT, 0)?;
        let sib_edge = self.public_edge(1, 2, FUNDING_AMOUNT, 0)?;
        let ch_att = att_edge.channel;
        let ch_sib = sib_edge.channel;
        self.step()?;

        let res_before = self.runtime.sample_resources()?;
        let mut tracked_payments: Vec<(Endpoint, Hash256)> = Vec::new();
        let mut audited_payments: Vec<(Endpoint, Endpoint, Hash256)> = Vec::new();

        // Attack 1: Oversized + malformed raw frames from attacker 0 -> victim 1.
        // Deliver oversized first, then malformed after reconnect, so both wire guards fire
        // deterministically and disconnect attacker 0 without disturbing victim 1 or sibling 1-2.
        let prev_malformed = self.runtime.links[&(1, 0)].malformed_disconnects();
        let oversized = Fault::FloodWire {
            from: 0,
            to: 1,
            actions: vec![InjectedWireAction::SendRawFrame {
                declared_len: P2P_OVERSIZED_FRAME_LEN,
                payload: vec![0xab; 64],
            }],
            allow_malformed_disconnect: true,
        }
        .inject(&mut self.runtime)?;
        self.until("victim disconnects attacker on oversized raw frame", |s| {
            Ok((s.runtime.links[&(1, 0)].malformed_disconnects() > prev_malformed).then_some(()))
        })?;
        oversized.heal(&mut self.runtime);
        self.coverage.hit("dos_p2p_oversized_disconnect");

        self.until("attacker reconnects before malformed raw frame", |s| {
            Ok(s.runtime.link(0, 1).then_some(()))
        })?;
        let malformed = Fault::FloodWire {
            from: 0,
            to: 1,
            actions: vec![InjectedWireAction::SendRawFrame {
                declared_len: 16,
                payload: vec![0xff; 16],
            }],
            allow_malformed_disconnect: true,
        }
        .inject(&mut self.runtime)?;
        self.until("victim disconnects attacker on malformed raw frame", |s| {
            Ok(
                (s.runtime.links[&(1, 0)].malformed_disconnects() >= prev_malformed + 2)
                    .then_some(()),
            )
        })?;
        malformed.heal(&mut self.runtime);
        self.coverage.hit("dos_p2p_malformed_disconnect");

        ensure!(
            self.runtime.node_available(1),
            "victim {} became unavailable after raw frame DoS",
            NAMES[1]
        );
        let probe1 = self.assert_sibling_payment(&ch_sib, 500 * 100_000_000, 0x11)?;
        tracked_payments.push((Endpoint::Public(1), probe1));
        audited_payments.push((Endpoint::Public(1), Endpoint::Public(2), probe1));

        // Attack 2: Valid-channel duplicate frames + 40 invalid semantic frames on ch_att.
        // Arm DuplicatePeerFrame before reestablishment so ReestablishChannelV2 is duplicated,
        // then blast 40 invalid AddTlc / CommitmentSignedV2 / RevokeAndAckV2 frames.
        let dup_fault = Fault::DuplicatePeerFrame {
            from: 0,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::Any, ch_att),
            copies: 3,
            max_triggers: Some(6),
        }
        .inject(&mut self.runtime)?;
        self.wait_online(0, 1, &ch_att)?;

        let att_before_0 = self
            .runtime
            .channel(0, &ch_att)
            .context("missing ch_att on attacker 0")?;
        let att_before_1 = self
            .runtime
            .channel(1, &ch_att)
            .context("missing ch_att on victim 1")?;
        let att_balances_before = (
            att_before_0.get_local_balance(),
            att_before_0.get_remote_balance(),
            att_before_1.get_local_balance(),
            att_before_1.get_remote_balance(),
        );
        let valid_nonce = att_before_0
            .session
            .remote_nonce
            .clone()
            .or_else(|| att_before_0.session.bootstrap_remote_nonce.clone())
            .context("missing valid PubNonce from ch_att")?;
        let shutdown_script = att_before_0.get_local_shutdown_script();
        let reserved_ckb_amount = att_before_0.local_reserved_ckb_amount;
        let nonce_json = serde_json::to_value(ChannelReadyV2 {
            channel_id: ch_att,
            next_commitment_number: 0,
            next_commitment_nonce: valid_nonce.clone(),
        })?["next_commitment_nonce"]
            .clone();

        let mut semantic_actions = Vec::with_capacity(40);
        for i in 0..15u64 {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0] = 0xa0;
            hash_bytes[1..9].copy_from_slice(&i.to_le_bytes());
            semantic_actions.push(InjectedWireAction::SendFrame(FiberMessage::add_tlc(
                AddTlc {
                    channel_id: ch_att,
                    tlc_id: 1_000 + i,
                    amount: 0,
                    payment_hash: Hash256::from(hash_bytes),
                    expiry: self.clock_ms().saturating_add(3_600_000),
                    hash_algorithm: HashAlgorithm::CkbHash,
                    onion_packet: None,
                },
            )));
        }
        for i in 0..15u64 {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0] = 0xa1;
            hash_bytes[1..9].copy_from_slice(&i.to_le_bytes());
            semantic_actions.push(InjectedWireAction::SendFrame(FiberMessage::add_tlc(
                AddTlc {
                    channel_id: ch_att,
                    tlc_id: 2_000 + i,
                    amount: 100_000_000,
                    payment_hash: Hash256::from(hash_bytes),
                    expiry: 1,
                    hash_algorithm: HashAlgorithm::CkbHash,
                    onion_packet: None,
                },
            )));
        }
        let sig_bytes = [0x11u8; 32];
        for i in 0..5u64 {
            let forged_cs: CommitmentSignedV2 = serde_json::from_value(json!({
                "channel_id": ch_att,
                "commitment_number": 9_999u64 + i,
                "funding_tx_partial_signature": sig_bytes,
                "funding_nonce": nonce_json.clone(),
                "revocation_nonce": nonce_json.clone(),
            }))?;
            semantic_actions.push(InjectedWireAction::SendFrame(
                FiberMessage::commitment_signed_v2(forged_cs),
            ));
        }
        for i in 0..5u64 {
            let forged_ack: RevokeAndAckV2 = serde_json::from_value(json!({
                "channel_id": ch_att,
                "commitment_number": 9_999u64 + i,
                "revocation_partial_signature": sig_bytes,
                "revocation_nonce": nonce_json.clone(),
                "next_per_commitment_point": Privkey::from([0x22u8; 32]).pubkey(),
                "next_commitment_nonce": nonce_json.clone(),
            }))?;
            semantic_actions.push(InjectedWireAction::SendFrame(
                FiberMessage::revoke_and_ack_v2(forged_ack),
            ));
        }
        ensure!(semantic_actions.len() == 40);

        let sent_before_semantic = self.runtime.links[&(0, 1)].injected_sent();
        let semantic_flood = Fault::FloodWire {
            from: 0,
            to: 1,
            actions: semantic_actions,
            allow_malformed_disconnect: false,
        }
        .inject(&mut self.runtime)?;
        self.until("40 invalid semantic frames transmitted to victim", |s| {
            Ok(
                (s.runtime.links[&(0, 1)].injected_sent() >= sent_before_semantic + 40)
                    .then_some(()),
            )
        })?;
        for _ in 0..20 {
            self.step()?;
        }
        semantic_flood.heal(&mut self.runtime);
        dup_fault.heal(&mut self.runtime);
        self.coverage.hit("dos_p2p_semantic_flood");

        ensure!(
            self.runtime.node_available(1),
            "victim {} became unavailable after semantic frame flood",
            NAMES[1]
        );
        let att_after_0 = self
            .runtime
            .channel(0, &ch_att)
            .context("missing ch_att on attacker 0 after semantic flood")?;
        let att_after_1 = self
            .runtime
            .channel(1, &ch_att)
            .context("missing ch_att on victim 1 after semantic flood")?;
        let att_balances_after = (
            att_after_0.get_local_balance(),
            att_after_0.get_remote_balance(),
            att_after_1.get_local_balance(),
            att_after_1.get_remote_balance(),
        );
        ensure!(
            att_balances_before == att_balances_after,
            "ch_att balances mutated under invalid semantic flood: before={att_balances_before:?} after={att_balances_after:?}"
        );
        ensure!(
            att_after_1.tlc_state.all_tlcs().next().is_none(),
            "victim ch_att accepted invalid TLCs from semantic flood"
        );
        let probe2 = self.assert_sibling_payment(&ch_sib, 400 * 100_000_000, 0x12)?;
        tracked_payments.push((Endpoint::Public(1), probe2));
        audited_payments.push((Endpoint::Public(1), Endpoint::Public(2), probe2));

        // Attack 2b: Unknown-channel frame burst triggering production PeerMessagePolicy ban
        // (`PEER_MESSAGE_VIOLATION_BAN_THRESHOLD = 20`), real disconnect + ban rejection,
        // and clean recovery after virtual clock advances past `ban_duration_ms`.
        let mut unknown_ch_actions = Vec::with_capacity(24);
        for i in 0..24u64 {
            let mut cid_bytes = [0u8; 32];
            cid_bytes[0] = 0xee;
            cid_bytes[1..9].copy_from_slice(&i.to_le_bytes());
            let forged_cs: CommitmentSignedV2 = serde_json::from_value(json!({
                "channel_id": Hash256::from(cid_bytes),
                "commitment_number": 1u64,
                "funding_tx_partial_signature": sig_bytes,
                "funding_nonce": nonce_json.clone(),
                "revocation_nonce": nonce_json.clone(),
            }))?;
            unknown_ch_actions.push(InjectedWireAction::SendFrame(
                FiberMessage::commitment_signed_v2(forged_cs),
            ));
        }
        let ban_flood = Fault::FloodWire {
            from: 0,
            to: 1,
            actions: unknown_ch_actions,
            allow_malformed_disconnect: true,
        }
        .inject(&mut self.runtime)?;
        self.until(
            "victim PeerMessagePolicy bans and disconnects attacker 0",
            |s| Ok((!s.runtime.link(0, 1)).then_some(())),
        )?;
        ban_flood.heal(&mut self.runtime);
        for _ in 0..10 {
            self.step()?;
            ensure!(
                !self.runtime.link(0, 1),
                "banned attacker 0 unexpectedly reconnected to victim 1 during ban window"
            );
        }
        self.coverage.hit("dos_p2p_peer_message_policy_ban");
        let unban_deadline = self.clock_ms().saturating_add(PEER_BAN_DURATION_MS + 1_000);
        self.advance_clock_past(unban_deadline);
        self.wait_online(0, 1, &ch_att)?;

        // Attack 3: OpenChannelV2 flood (25 distinct temp channels > per-peer cap of 20).
        let chain_hash = get_chain_hash();
        let commitment_delay_epoch =
            EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1).full_value();
        let mut open_actions = Vec::with_capacity(OPEN_CHANNEL_FLOOD_COUNT);
        for i in 0..OPEN_CHANNEL_FLOOD_COUNT {
            let tag = (i + 1) as u8;
            let mut cid_bytes = [0u8; 32];
            cid_bytes[0] = 0xd0;
            cid_bytes[1] = tag;
            let open_msg = OpenChannelV2 {
                chain_hash,
                channel_id: Hash256::from(cid_bytes),
                funding_udt_type_script: None,
                funding_amount: FUNDING_AMOUNT,
                shutdown_script: shutdown_script.clone(),
                reserved_ckb_amount,
                funding_fee_rate: DEFAULT_FEE_RATE,
                commitment_fee_rate: DEFAULT_COMMITMENT_FEE_RATE,
                commitment_delay_epoch,
                max_tlc_value_in_flight: FUNDING_AMOUNT,
                max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
                funding_pubkey: Privkey::from([0x30u8.wrapping_add(tag); 32]).pubkey(),
                tlc_basepoint: Privkey::from([0x50u8.wrapping_add(tag); 32]).pubkey(),
                first_per_commitment_point: Privkey::from([0x70u8.wrapping_add(tag); 32]).pubkey(),
                second_per_commitment_point: Privkey::from([0x90u8.wrapping_add(tag); 32]).pubkey(),
                channel_announcement_nonce: None,
                initial_commitment_nonce: valid_nonce.clone(),
                channel_flags: ChannelFlags::empty(),
                channel_features: 1,
            };
            open_actions.push(InjectedWireAction::SendFrame(
                FiberMessage::open_channel_v2(open_msg),
            ));
        }
        let sent_before_open = self.runtime.links[&(0, 1)].injected_sent();
        let open_flood = Fault::FloodWire {
            from: 0,
            to: 1,
            actions: open_actions,
            allow_malformed_disconnect: false,
        }
        .inject(&mut self.runtime)?;
        self.until(
            "25 OpenChannelV2 flood frames sent and victim pending cap reached",
            |s| {
                let sent_done = s.runtime.links[&(0, 1)].injected_sent()
                    >= sent_before_open + OPEN_CHANNEL_FLOOD_COUNT as u64;
                let cap_reached =
                    s.runtime.nodes.borrow()[1].pending_channels.len() >= OPEN_CHANNEL_PER_PEER_CAP;
                Ok((sent_done && cap_reached).then_some(()))
            },
        )?;
        for _ in 0..20 {
            self.step()?;
        }
        open_flood.heal(&mut self.runtime);
        let victim_pending = self.runtime.nodes.borrow()[1].pending_channels.len();
        ensure!(
            victim_pending > 0 && victim_pending <= OPEN_CHANNEL_PER_PEER_CAP,
            "victim pending_channels={victim_pending} violated per-peer cap {OPEN_CHANNEL_PER_PEER_CAP}"
        );
        self.coverage.hit("dos_p2p_open_channel_cap");
        self.runtime.note(format_args!(
            "victim {} enforced to_be_accepted_channels cap: pending={victim_pending}/{OPEN_CHANNEL_FLOOD_COUNT}",
            NAMES[1]
        ));

        // Disconnect attacker 0-1 and verify honest sibling 2 can still open a fresh channel with 1.
        self.runtime.reset_link(0, 1);
        let sib_edge_2 = self.public_edge(2, 1, FUNDING_AMOUNT, 0)?;
        self.wait_online(2, 1, &sib_edge_2.channel)?;
        self.wait_online(0, 1, &ch_att)?;
        self.runtime.note(format_args!(
            "honest {} opened fresh channel {} with victim {} despite attacker OpenChannelV2 flood",
            NAMES[2], sib_edge_2.channel, NAMES[1]
        ));

        // Attack 4: Gossip burst (64 synthetic signed NodeAnnouncements) + Resource Bound Audit.
        let now_ms = self.clock_ms();
        let mut gossip_burst = Vec::with_capacity(GOSSIP_BURST_COUNT);
        for i in 0..GOSSIP_BURST_COUNT {
            let mut key_bytes = [0u8; 32];
            key_bytes[0] = 0xe0;
            key_bytes[1] = (i % 16) as u8 + 1;
            let key = Privkey::from(key_bytes);
            let mut name_bytes = [0u8; 32];
            name_bytes[..4].copy_from_slice(b"dos-");
            name_bytes[4] = b'0' + (i % 10) as u8;
            let ann = NodeAnnouncement::new_signed(
                AnnouncedNodeName(name_bytes),
                FeatureVector::default(),
                Vec::new(),
                &key,
                chain_hash,
                now_ms.saturating_add(i as u64 + 1),
                0,
                UdtCfgInfos(Vec::new()),
                "0.0.0-dos".to_owned(),
            );
            gossip_burst.push(BroadcastMessageWithTimestamp::NodeAnnouncement(ann));
        }
        self.runtime.inject_gossip(&[1], gossip_burst)?;
        for _ in 0..20 {
            self.step()?;
        }
        self.coverage.hit("dos_p2p_gossip_burst");

        let probe3 = self.assert_sibling_payment(&ch_sib, 300 * 100_000_000, 0x13)?;
        tracked_payments.push((Endpoint::Public(1), probe3));
        audited_payments.push((Endpoint::Public(1), Endpoint::Public(2), probe3));

        let res_after = self.runtime.sample_resources()?;
        ResourceLimits {
            max_steps: Some(15_000),
            max_open_channels: Some(4),
            max_pending_channels: Some(OPEN_CHANNEL_PER_PEER_CAP + 4),
            max_actor_children: Some(32),
            max_store_row_growth: Some(2_000),
            max_store_byte_growth: Some(16 * 1024 * 1024),
            ..Default::default()
        }
        .check(&res_before, &res_after)?;

        LivenessOracle::assert_converged(&self.runtime, &tracked_payments, &[])?;
        ConsistencyOracle::audit(&self.runtime, &audited_payments, &[])?;
        self.runtime.note("peer_protocol_dos_and_flood passed");
        Ok(())
    }

    /// Exercise Hosted LSP JSON-RPC floods (malformed JSON, oversized frames, revoked Biscuit
    /// token storm, replayed registration `request_id` storm) and offline deferred delivery
    /// buffer flooding while proving honest tenant non-starvation and bounded resources.
    pub(super) fn lsp_rpc_and_buffer_dos(&mut self) -> Result<()> {
        let lsp_node = self.lsp_node()?;
        self.start_lsp_watchtower()?;
        let _public_edge =
            self.open_between(0, lsp_node, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        self.wait_trampoline_ready(0, lsp_node)?;
        for wallet in 0..3 {
            self.wait_wallet_online(wallet)?;
        }

        let tenant_0 = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        let tenant_1 = self.wallet_call(1, |reply| WalletCommand::Register { reply })?;
        let tenant_2 = self.wallet_call(2, |reply| WalletCommand::Register { reply })?;

        let ch_0 = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_0, ch_0)?;

        let ch_1 = self.wallet_call(1, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_1, ch_1)?;

        // Confirm max_active_tenants=2 is actively enforced via real admin JSON-RPC (`lsp_ensure_tenant`).
        let slot_limit_res = self.dos_admin_rpc_raw(
            "lsp_ensure_tenant",
            json!([{"tenant_id": tenant_2.as_str()}]),
        );
        ensure!(
            slot_limit_res.is_err(),
            "max_active_tenants=2 unexpectedly allowed activating cold tenant SDK-2 via lsp_ensure_tenant"
        );
        let status: LspServiceStatus =
            serde_json::from_value(self.dos_admin_rpc("lsp_get_status", json!([]))?)?;
        ensure!(
            status.active_tenants == 2 && status.registered_tenants == 3,
            "unexpected lsp_get_status: {status:?}"
        );
        let list: ListLspTenantsResult =
            serde_json::from_value(self.dos_admin_rpc("lsp_list_tenants", json!([]))?)?;
        ensure!(
            list.tenants.len() == 3,
            "unexpected lsp_list_tenants count: {}",
            list.tenants.len()
        );

        let res_before = self.runtime.sample_resources_exact()?;
        let mut tracked_payments: Vec<(Endpoint, Hash256)> = Vec::new();
        let mut audited_payments: Vec<(Endpoint, Endpoint, Hash256)> = Vec::new();
        let mut tracked_deliveries: Vec<Hash256> = Vec::new();

        // Attack 1: Malformed JSON + real jsonrpsee oversized HTTP body (>10 MiB) + oversized batch (>32).
        let malformed_report: RpcFloodReport =
            self.wallet_call(0, |reply| WalletCommand::RpcFlood {
                spec: RpcFloodSpec {
                    concurrency: 8,
                    total_requests: 40,
                    kind: RpcFloodKind::MalformedJson {
                        raw_payload: "{malformed-json-rpc-dos".to_owned(),
                    },
                },
                reply,
            })?;
        ensure!(
            malformed_report.sent == 40
                && malformed_report.ok == 0
                && (malformed_report.rpc_errors + malformed_report.transport_errors)
                    == malformed_report.sent,
            "malformed JSON flood unexpected report: {malformed_report:?}"
        );
        self.coverage.hit("dos_lsp_malformed_json");

        let oversized_report: RpcFloodReport =
            self.wallet_call(0, |reply| WalletCommand::RpcFlood {
                spec: RpcFloodSpec {
                    concurrency: 2,
                    total_requests: 4,
                    kind: RpcFloodKind::OversizedBody {
                        body_len: LSP_OVERSIZED_BODY_LEN,
                    },
                },
                reply,
            })?;
        ensure!(
            oversized_report.sent == 4
                && oversized_report.ok == 0
                && (oversized_report.rpc_errors + oversized_report.transport_errors)
                    == oversized_report.sent,
            "oversized RPC body flood unexpected report: {oversized_report:?}"
        );
        self.coverage.hit("dos_lsp_oversized_frame");

        let batch_report: RpcFloodReport =
            self.wallet_call(0, |reply| WalletCommand::RpcFlood {
                spec: RpcFloodSpec {
                    concurrency: 4,
                    total_requests: 8,
                    kind: RpcFloodKind::OversizedBatch {
                        count: LSP_OVERSIZED_BATCH_COUNT,
                    },
                },
                reply,
            })?;
        ensure!(
            batch_report.sent == 8
                && batch_report.ok == 0
                && (batch_report.rpc_errors + batch_report.transport_errors) == batch_report.sent,
            "oversized JSON-RPC batch flood unexpected report: {batch_report:?}"
        );
        self.coverage.hit("dos_lsp_oversized_batch");

        // Activate previously-unused RpcFloodKind variants: OversizedFrame + ValidBurst.
        let frame_report: RpcFloodReport =
            self.wallet_call(0, |reply| WalletCommand::RpcFlood {
                spec: RpcFloodSpec {
                    concurrency: 2,
                    total_requests: 4,
                    kind: RpcFloodKind::OversizedFrame {
                        declared_len: (32 * 1024 * 1024) as u32,
                        payload_len: 128,
                    },
                },
                reply,
            })?;
        ensure!(
            frame_report.sent == 4 && frame_report.ok == 0 && frame_report.transport_errors == 4,
            "oversized RPC frame flood unexpected report: {frame_report:?}"
        );
        self.coverage.hit("dos_lsp_oversized_wire_frame");

        let valid_burst_report: RpcFloodReport =
            self.wallet_call(0, |reply| WalletCommand::RpcFlood {
                spec: RpcFloodSpec {
                    concurrency: 8,
                    total_requests: 24,
                    kind: RpcFloodKind::ValidBurst {
                        token: None,
                        method: "list_channels",
                        params: json!([ListChannelsParams {
                            pubkey: None,
                            include_closed: Some(true),
                            only_pending: None,
                        }]),
                    },
                },
                reply,
            })?;
        ensure!(
            valid_burst_report.sent == 24 && valid_burst_report.ok == 24,
            "valid RPC burst unexpectedly failed: {valid_burst_report:?}"
        );
        self.coverage.hit("dos_lsp_valid_burst");

        ensure!(
            self.runtime.node_available(lsp_node) && self.runtime.lsp_slot.borrow().is_some(),
            "LSP went offline under malformed/oversized RPC flood"
        );
        let p_honest_1 =
            self.settle_inbound_tenant_payment(1, &tenant_1, 500 * 100_000_000, 0x21)?;
        tracked_payments.push((Endpoint::Public(0), p_honest_1));
        audited_payments.push((
            Endpoint::Public(0),
            Endpoint::Tenant(tenant_1.clone()),
            p_honest_1,
        ));
        tracked_deliveries.push(p_honest_1);

        // Attack 2: Revoked Biscuit token storm + replayed registration request_id storm.
        self.wait_tenant_idle(&tenant_0)?;
        let revoked_token = self
            .wallet_call(0, |reply| WalletCommand::CurrentToken { reply })?
            .context("SDK-0 missing current Biscuit token")?;
        let prev_refreshes = self.runtime.wallets.borrow()[0].token_refreshes;
        // Pause SDK-0 background polling during the storm so we cleanly observe the
        // automatic post-storm token refresh once polling resumes.
        self.runtime.wallets.borrow()[0].signing_paused.set(true);

        let revoke: RevokeLspTenantTokensResult = serde_json::from_value(self.dos_admin_rpc(
            "lsp_revoke_tenant_tokens",
            json!([{"tenant_id": tenant_0.as_str()}]),
        )?)?;
        let new_epoch = revoke.token_epoch;
        self.runtime.note(format_args!(
            "revoked {} Biscuit tokens via admin RPC -> epoch={new_epoch}",
            WALLET_HOSTS[0]
        ));

        let list_params = ListChannelsParams {
            pubkey: None,
            include_closed: Some(true),
            only_pending: None,
        };
        let revoked_report: RpcFloodReport =
            self.wallet_call(0, |reply| WalletCommand::RpcFlood {
                spec: RpcFloodSpec {
                    concurrency: 8,
                    total_requests: 40,
                    kind: RpcFloodKind::RevokedToken {
                        token: revoked_token.clone(),
                        method: "list_channels",
                        params: json!([list_params]),
                    },
                },
                reply,
            })?;
        ensure!(
            revoked_report.sent == 40
                && revoked_report.ok == 0
                && (revoked_report.rpc_errors + revoked_report.transport_errors)
                    == revoked_report.sent,
            "revoked Biscuit token storm unexpectedly succeeded: {revoked_report:?}"
        );
        // Crash & restart LSP immediately after `lsp_revoke_tenant_tokens` and verify the
        // revoked token epoch is durably enforced across restart (not merely in-memory!).
        self.runtime.crash(lsp_node);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(lsp_node);
        self.wait_lsp_ready()?;
        self.start_lsp_watchtower()?;
        self.until("Public A reconnects after token-revoke crash", |s| {
            Ok(s.runtime.link(0, lsp_node).then_some(()))
        })?;
        let revoked_after_restart: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| {
                WalletCommand::RawRpc {
                    bearer_token: Some(revoked_token),
                    raw_payload: json!({
                        "jsonrpc": "2.0",
                        "id": 99,
                        "method": "list_channels",
                        "params": [list_params],
                    })
                    .to_string(),
                    reply,
                }
            })?)?;
        ensure!(
            revoked_after_restart.get("error").is_some(),
            "ORACLE VIOLATION: revoked Biscuit token was accepted after LSP restart: {revoked_after_restart}"
        );
        self.coverage
            .hit("dos_lsp_revoked_token_durable_after_restart");
        self.coverage.hit("dos_lsp_revoked_token_storm");

        let replay_report: RpcFloodReport =
            self.wallet_call(0, |reply| WalletCommand::RpcFlood {
                spec: RpcFloodSpec {
                    concurrency: 8,
                    total_requests: 24,
                    kind: RpcFloodKind::ReplayedLastRegistration,
                },
                reply,
            })?;
        ensure!(
            replay_report.sent == 24
                && replay_report.ok == 0
                && (replay_report.rpc_errors + replay_report.transport_errors)
                    == replay_report.sent,
            "replayed registration request_id storm unexpectedly succeeded: {replay_report:?}"
        );
        self.coverage.hit("dos_lsp_replayed_registration_storm");

        self.runtime.wallets.borrow()[0].signing_paused.set(false);
        self.until("SDK-0 auto-refreshes revoked Biscuit token", |s| {
            Ok((s.runtime.wallets.borrow()[0].token_refreshes > prev_refreshes).then_some(()))
        })?;
        let p_sdk0_recovered =
            self.settle_inbound_tenant_payment(0, &tenant_0, 400 * 100_000_000, 0x22)?;
        tracked_payments.push((Endpoint::Public(0), p_sdk0_recovered));
        audited_payments.push((
            Endpoint::Public(0),
            Endpoint::Tenant(tenant_0.clone()),
            p_sdk0_recovered,
        ));
        tracked_deliveries.push(p_sdk0_recovered);

        // Activate previously-unused `RpcFloodKind::ReplayedLastChannelSig` after a live payment!
        let sig_replay_report: RpcFloodReport =
            self.wallet_call(0, |reply| WalletCommand::RpcFlood {
                spec: RpcFloodSpec {
                    concurrency: 4,
                    total_requests: 12,
                    kind: RpcFloodKind::ReplayedLastChannelSig,
                },
                reply,
            })?;
        ensure!(
            sig_replay_report.sent == 12 && sig_replay_report.transport_errors == 0,
            "replayed channel signature flood unexpected report: {sig_replay_report:?}"
        );
        self.coverage.hit("dos_lsp_replayed_channel_sig_storm");

        // Attack 2b: Clock skew rejection, natural Biscuit TTL expiry (token_ttl_secs=60),
        // backward NTP step, and proactive near-expiry token refresh.
        self.wait_tenant_idle(&tenant_0)?;
        self.runtime.wallets.borrow()[0].clock_skew_ms.set(60_000);
        let ahead_err = self.wallet_call(0, |reply| WalletCommand::RefreshToken { reply });
        ensure!(
            ahead_err.is_err(),
            "LSP unexpectedly accepted +60s future-skewed registration timestamp"
        );
        self.runtime.wallets.borrow()[0].clock_skew_ms.set(-600_000);
        let behind_err = self.wallet_call(0, |reply| WalletCommand::RefreshToken { reply });
        ensure!(
            behind_err.is_err(),
            "LSP unexpectedly accepted -10min past-skewed registration timestamp"
        );
        self.runtime.wallets.borrow()[0].clock_skew_ms.set(0);
        self.coverage.hit("dos_lsp_clock_skew_rejected");

        // Pause SDK-0 polling and disable proactive refresh to observe real server-side
        // Biscuit TTL expiry rejection after advancing virtual clock past 60s.
        self.runtime.wallets.borrow()[0].signing_paused.set(true);
        self.runtime.wallets.borrow()[0]
            .skip_proactive_token_refresh
            .set(true);
        let expiring_token = self
            .wallet_call(0, |reply| WalletCommand::CurrentToken { reply })?
            .context("SDK-0 missing current token before expiry test")?;
        let refreshes_before_expiry = self.runtime.wallets.borrow()[0].token_refreshes;
        self.advance_clock_by(65_000);
        let expired_resp = self.wallet_call(0, |reply| WalletCommand::RawRpc {
            bearer_token: Some(expiring_token.clone()),
            raw_payload: json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "list_channels",
                "params": [list_params],
            })
            .to_string(),
            reply,
        })?;
        let expired_val: serde_json::Value = serde_json::from_str(&expired_resp)?;
        ensure!(
            expired_val.get("error").is_some(),
            "ORACLE VIOLATION: expired Biscuit token was accepted after 65s (>60s TTL): {expired_resp}"
        );
        self.coverage.hit("dos_lsp_biscuit_ttl_expiry_rejected");

        // Backward NTP step of 2s still leaves token expired (63s > 60s) and must not stall node/wallet.
        self.step_clock_backward_by(2_000);
        let expired_after_ntp = self.wallet_call(0, |reply| WalletCommand::RawRpc {
            bearer_token: Some(expiring_token),
            raw_payload: json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "list_channels",
                "params": [list_params],
            })
            .to_string(),
            reply,
        })?;
        let expired_after_ntp_val: serde_json::Value = serde_json::from_str(&expired_after_ntp)?;
        ensure!(
            expired_after_ntp_val.get("error").is_some(),
            "expired Biscuit token accepted after 2s backward NTP step: {expired_after_ntp}"
        );
        self.runtime.wallets.borrow()[0].signing_paused.set(false);
        self.until("SDK-0 recovers from naturally expired Biscuit token", |s| {
            Ok(
                (s.runtime.wallets.borrow()[0].token_refreshes > refreshes_before_expiry)
                    .then_some(()),
            )
        })?;
        // Now enable proactive near-expiry refresh and advance 56s (<5s remaining) to verify
        // SDK proactively rotates credentials BEFORE expiry.
        self.runtime.wallets.borrow()[0]
            .skip_proactive_token_refresh
            .set(false);
        let refreshes_before_proactive = self.runtime.wallets.borrow()[0].token_refreshes;
        self.advance_clock_by(56_000);
        self.until(
            "SDK-0 proactively refreshes near-expiry Biscuit token",
            |s| {
                Ok(
                    (s.runtime.wallets.borrow()[0].token_refreshes > refreshes_before_proactive)
                        .then_some(()),
                )
            },
        )?;
        self.coverage.hit("dos_lsp_proactive_token_refresh");
        // Ensure SDK-1 also rotates its token cleanly after the 120s virtual clock advance.
        let _ = self.wallet_call(1, |reply| WalletCommand::RefreshToken { reply })?;

        // Attack 2c: Complete Auth Bypass Matrix (missing/forged bearer, tenant->admin allowlist,
        // cross-tenant isolation, tenant local_settlement_key rejection, mixed batch, notification).
        let sdk0_token = self
            .wallet_call(0, |reply| WalletCommand::CurrentToken { reply })?
            .context("SDK-0 missing refreshed token")?;
        // 1. Missing bearer token.
        let missing_auth: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| {
                WalletCommand::RawRpc {
                    bearer_token: None,
                    raw_payload: json!({
                        "jsonrpc": "2.0",
                        "id": 10,
                        "method": "list_channels",
                        "params": [list_params],
                    })
                    .to_string(),
                    reply,
                }
            })?)?;
        ensure!(
            missing_auth.get("error").is_some(),
            "missing bearer token was accepted: {missing_auth}"
        );
        // 2. Forged bearer token.
        let forged_auth: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| {
                WalletCommand::RawRpc {
                    bearer_token: Some("forged.not.a.valid.biscuit".to_owned()),
                    raw_payload: json!({
                        "jsonrpc": "2.0",
                        "id": 11,
                        "method": "list_channels",
                        "params": [list_params],
                    })
                    .to_string(),
                    reply,
                }
            })?)?;
        ensure!(
            forged_auth.get("error").is_some(),
            "forged bearer token was accepted: {forged_auth}"
        );
        // 3. Tenant token invoking admin methods.
        for admin_method in ["lsp_list_tenants", "lsp_evict_tenant"] {
            let params = if admin_method == "lsp_evict_tenant" {
                json!([{"tenant_id": tenant_1.as_str()}])
            } else {
                json!([])
            };
            let tenant_admin: serde_json::Value =
                serde_json::from_str(&self.wallet_call(0, |reply| {
                    WalletCommand::RawRpc {
                        bearer_token: Some(sdk0_token.clone()),
                        raw_payload: json!({
                            "jsonrpc": "2.0",
                            "id": 12,
                            "method": admin_method,
                            "params": params,
                        })
                        .to_string(),
                        reply,
                    }
                })?)?;
            ensure!(
                tenant_admin.get("error").is_some(),
                "tenant token unexpectedly authorized admin method {admin_method}: {tenant_admin}"
            );
        }
        // 4. Cross-tenant isolation: SDK-0 querying SDK-1's channel/invoice.
        let cross_ch: serde_json::Value = serde_json::from_str(&self.wallet_call(0, |reply| {
            WalletCommand::RawRpc {
                bearer_token: Some(sdk0_token.clone()),
                raw_payload: json!({
                    "jsonrpc": "2.0",
                    "id": 13,
                    "method": "get_channel_signing_status",
                    "params": [{"channel_id": ch_1}],
                })
                .to_string(),
                reply,
            }
        })?)?;
        ensure!(
            cross_ch.get("error").is_some(),
            "SDK-0 token accessed SDK-1 channel signing status: {cross_ch}"
        );
        let cross_inv: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| {
                WalletCommand::RawRpc {
                    bearer_token: Some(sdk0_token.clone()),
                    raw_payload: json!({
                        "jsonrpc": "2.0",
                        "id": 14,
                        "method": "get_invoice",
                        "params": [{"payment_hash": p_honest_1, "tenant_id": tenant_1.as_str()}],
                    })
                    .to_string(),
                    reply,
                }
            })?)?;
        ensure!(
            cross_inv.get("error").is_some(),
            "SDK-0 token accessed SDK-1 invoice via tenant_id override: {cross_inv}"
        );
        // 5. Tenant token registering watchtower channel with private `local_settlement_key`.
        let peer0_key = self.runtime.peers[0];
        let lsp_key = self.runtime.peers[lsp_node];
        let wt_priv_payload = json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "create_watch_channel",
            "params": [{
                "channel_id": Hash256::from([0x99; 32]),
                "funding_udt_type_script": null,
                "local_settlement_key": "0x1111111111111111111111111111111111111111111111111111111111111111",
                "remote_settlement_key": lsp_key,
                "local_funding_pubkey": peer0_key,
                "remote_funding_pubkey": lsp_key,
                "settlement_data": {
                    "local_amount": "0x0",
                    "remote_amount": "0x0",
                    "tlcs": []
                },
                "channel_features": "0x1"
            }],
        })
        .to_string();
        let wt_priv_key_resp: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| WalletCommand::RawRpc {
                bearer_token: Some(sdk0_token.clone()),
                raw_payload: wt_priv_payload,
                reply,
            })?)?;
        ensure!(
            wt_priv_key_resp.get("error").is_some(),
            "tenant token unexpectedly registered private local_settlement_key: {wt_priv_key_resp}"
        );
        // 6. Mixed JSON-RPC batch (valid tenant call + unauthorized admin call) + unauthenticated notification.
        let mixed_batch: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| {
                WalletCommand::RawRpc {
                    bearer_token: Some(sdk0_token.clone()),
                    raw_payload: json!([
                        {
                            "jsonrpc": "2.0",
                            "id": 101,
                            "method": "list_channels",
                            "params": [list_params]
                        },
                        {
                            "jsonrpc": "2.0",
                            "id": 102,
                            "method": "lsp_list_tenants",
                            "params": []
                        }
                    ])
                    .to_string(),
                    reply,
                }
            })?)?;
        let batch_arr = mixed_batch
            .as_array()
            .context("mixed JSON-RPC batch did not return array")?;
        ensure!(
            batch_arr.len() == 2
                && batch_arr[0].get("result").is_some()
                && batch_arr[1].get("error").is_some(),
            "mixed batch auth enforcement unexpected: {mixed_batch}"
        );
        let unauth_notif = self.wallet_call(0, |reply| WalletCommand::RawRpc {
            bearer_token: None,
            raw_payload: json!({
                "jsonrpc": "2.0",
                "method": "list_channels",
                "params": [list_params],
            })
            .to_string(),
            reply,
        })?;
        ensure!(
            unauth_notif.is_empty()
                || serde_json::from_str::<serde_json::Value>(&unauth_notif)
                    .ok()
                    .and_then(|v| v.get("error").cloned())
                    .is_some(),
            "unauthenticated JSON-RPC notification unexpectedly returned result: {unauth_notif}"
        );
        self.coverage.hit("dos_lsp_auth_bypass_matrix");

        // Attack 2c-extra: Biscuit wrong-root token + attenuated check-false token + fiber-json-types
        // boundary deserialization matrix (malformed hex, u128/u64 overflow, unknown enum tags, invalid pubkey).
        let wrong_root_key =
            biscuit_auth::PrivateKey::from_bytes(&[0xee; 32], biscuit_auth::Algorithm::Ed25519)
                .map_err(|err| anyhow::anyhow!("wrong-root key: {err}"))?;
        let wrong_root = biscuit_auth::KeyPair::from(&wrong_root_key);
        let wrong_root_biscuit = fnn::simulation::build_biscuit(
            biscuit_auth::macros::biscuit!(
                r#"
                role("tenant");
                tenant("fake");
                read("channels");
                "#
            ),
            &wrong_root,
        )
        .map_err(|err| anyhow::anyhow!("build wrong-root biscuit: {err}"))?
        .to_base64()
        .map_err(|err| anyhow::anyhow!("encode wrong-root biscuit: {err}"))?;
        let wrong_root_resp: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| {
                WalletCommand::RawRpc {
                    bearer_token: Some(wrong_root_biscuit),
                    raw_payload: json!({
                        "jsonrpc": "2.0",
                        "id": 201,
                        "method": "list_channels",
                        "params": [list_params],
                    })
                    .to_string(),
                    reply,
                }
            })?)?;
        ensure!(
            wrong_root_resp.get("error").is_some(),
            "ORACLE VIOLATION: wrong-root Biscuit token was accepted: {wrong_root_resp}"
        );
        // Attenuate a genuine SDK-0 token with an unsatisfiable `check if false` block!
        let parsed_token = biscuit_auth::UnverifiedBiscuit::from_base64(&sdk0_token)
            .map_err(|err| anyhow::anyhow!("parse sdk0 biscuit: {err}"))?;
        let attenuated = parsed_token
            .append(biscuit_auth::macros::block!(r#"check if false;"#))
            .map_err(|err| anyhow::anyhow!("attenuate biscuit: {err}"))?
            .to_base64()
            .map_err(|err| anyhow::anyhow!("encode attenuated biscuit: {err}"))?;
        let atten_resp: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| {
                WalletCommand::RawRpc {
                    bearer_token: Some(attenuated),
                    raw_payload: json!({
                        "jsonrpc": "2.0",
                        "id": 202,
                        "method": "list_channels",
                        "params": [list_params],
                    })
                    .to_string(),
                    reply,
                }
            })?)?;
        ensure!(
            atten_resp.get("error").is_some(),
            "ORACLE VIOLATION: attenuated check-false Biscuit token was accepted: {atten_resp}"
        );
        self.coverage
            .hit("dos_lsp_biscuit_wrong_root_and_attenuation");

        // Boundary deserialization matrix on `fiber-json-types` through live LSP JSON-RPC endpoints.
        let malformed_rpc_cases = [
            // u128 overflow (> 2^128 - 1) in new_invoice amount
            json!({
                "jsonrpc": "2.0",
                "id": 301,
                "method": "new_invoice",
                "params": [{
                    "amount": "0x100000000000000000000000000000000",
                    "currency": "Fibd",
                    "payment_hash": Hash256::from([0x11; 32]),
                }]
            }),
            // unknown enum tag in currency
            json!({
                "jsonrpc": "2.0",
                "id": 302,
                "method": "new_invoice",
                "params": [{
                    "amount": "0x100",
                    "currency": "UnknownCurrencyVariant",
                    "payment_hash": Hash256::from([0x12; 32]),
                }]
            }),
            // malformed hex in pubkey filter
            json!({
                "jsonrpc": "2.0",
                "id": 303,
                "method": "list_channels",
                "params": [{"pubkey": "0xnot_hex_at_all"}]
            }),
            // u64 overflow in invoice expiry
            json!({
                "jsonrpc": "2.0",
                "id": 304,
                "method": "new_invoice",
                "params": [{
                    "amount": "0x100",
                    "currency": "Fibd",
                    "payment_hash": Hash256::from([0x13; 32]),
                    "expiry": "0x10000000000000000",
                }]
            }),
            // invalid Hash256 length in get_invoice
            json!({
                "jsonrpc": "2.0",
                "id": 305,
                "method": "get_invoice",
                "params": [{"payment_hash": "0x1234"}]
            }),
        ];
        for case in malformed_rpc_cases {
            let resp: serde_json::Value =
                serde_json::from_str(&self.wallet_call(0, |reply| WalletCommand::RawRpc {
                    bearer_token: Some(sdk0_token.clone()),
                    raw_payload: case.to_string(),
                    reply,
                })?)?;
            ensure!(
                resp.get("error").is_some(),
                "ORACLE VIOLATION: malformed fiber-json-types RPC payload was accepted: case={case} resp={resp}"
            );
        }
        // Direct fiber-json-types boundary checks for watchtower / payment / channel types.
        ensure!(
            serde_json::from_value::<fiber_json_types::NewInvoiceParams>(json!({
                "amount": "0xzzzz",
                "currency": "Fibd"
            }))
            .is_err()
                && serde_json::from_value::<fiber_json_types::ListPaymentsParams>(json!({
                    "limit": "0x10000000000000000"
                }))
                .is_err()
                && serde_json::from_value::<fiber_json_types::SubmitChannelSignatureParams>(
                    json!({
                        "channel_id": "0xdeadbeef",
                        "request_id": "0x1"
                    })
                )
                .is_err(),
            "fiber-json-types unexpectedly deserialized invalid boundary inputs"
        );
        self.coverage.hit("dos_fiber_json_types_boundary_matrix");

        // Attack 2d: Watchtower per-tenant quotas (max_watch_preimages_per_tenant=4, max_watch_channels_per_tenant=2).
        for idx in 0..4u8 {
            let pre = Hash256::from([0xc0 + idx; 32]);
            let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
            self.wallet_call(0, |reply| WalletCommand::CreateWatchPreimage {
                payment_hash: hash,
                preimage: pre,
                reply,
            })?;
        }
        let pre5 = Hash256::from([0xc4; 32]);
        let hash5: Hash256 = HashAlgorithm::CkbHash.hash(pre5).into();
        let pre5_res = self.wallet_call(0, |reply| WalletCommand::CreateWatchPreimage {
            payment_hash: hash5,
            preimage: pre5,
            reply,
        });
        ensure!(
            pre5_res.is_err(),
            "watchtower max_watch_preimages_per_tenant=4 unexpectedly accepted 5th preimage"
        );
        self.coverage.hit("dos_lsp_watchtower_preimage_quota");

        // SDK-0 already has 1 watched channel (ch_0); opening a 2nd channel fills 2/2 and a 3rd must
        // respect max_watch_channels_per_tenant=2 (tested via direct watchtower create_watch_channel RPC
        // using external pubkey, then cleaned up via remove_watch_channel).
        let syn_wt_1 = Hash256::from([0xd1; 32]);
        let syn_wt_2 = Hash256::from([0xd2; 32]);
        let make_wt_create = |cid: Hash256, id: u64| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "create_watch_channel",
                "params": [{
                    "channel_id": cid,
                    "funding_udt_type_script": null,
                    "local_settlement_key_pubkey": peer0_key,
                    "remote_settlement_key": lsp_key,
                    "local_funding_pubkey": peer0_key,
                    "remote_funding_pubkey": lsp_key,
                    "settlement_data": {
                        "local_amount": "0x0",
                        "remote_amount": "0x0",
                        "tlcs": []
                    },
                    "channel_features": "0x1"
                }],
            })
            .to_string()
        };
        let wt1_payload = make_wt_create(syn_wt_1, 21);
        let wt2_payload = make_wt_create(syn_wt_2, 22);
        let wt1_val: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| WalletCommand::RawRpc {
                bearer_token: Some(sdk0_token.clone()),
                raw_payload: wt1_payload,
                reply,
            })?)?;
        ensure!(
            wt1_val.get("error").is_none(),
            "2nd watched channel within quota=2 failed: {wt1_val}"
        );
        let wt2_val: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| WalletCommand::RawRpc {
                bearer_token: Some(sdk0_token.clone()),
                raw_payload: wt2_payload,
                reply,
            })?)?;
        ensure!(
            wt2_val.get("error").is_some(),
            "3rd watched channel exceeded max_watch_channels_per_tenant=2 yet succeeded: {wt2_val}"
        );
        let wt1_rm: serde_json::Value = serde_json::from_str(&self.wallet_call(0, |reply| {
            WalletCommand::RawRpc {
                bearer_token: Some(sdk0_token.clone()),
                raw_payload: json!({
                    "jsonrpc": "2.0",
                    "id": 23,
                    "method": "remove_watch_channel",
                    "params": [{"channel_id": syn_wt_1}],
                })
                .to_string(),
                reply,
            }
        })?)?;
        ensure!(
            wt1_rm.get("error").is_none(),
            "failed to remove synthetic watched channel: {wt1_rm}"
        );
        self.coverage.hit("dos_lsp_watchtower_channel_quota");

        // Attack 3: Offline deferred delivery buffer flood + per-tenant quota=8 rejection + honest tenant non-starvation.
        self.wait_tenant_idle(&tenant_0)?;
        let mut buffered_invoices = Vec::with_capacity(BUFFER_FLOOD_INVOICES);
        for i in 0..BUFFER_FLOOD_INVOICES {
            let mut pre_bytes = [0u8; 32];
            pre_bytes[0] = 0xb0;
            pre_bytes[1] = (i + 1) as u8;
            let preimage = Hash256::from(pre_bytes);
            let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
            let inv = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
                amount: 200 * 100_000_000,
                payment_hash,
                preimage,
                reply,
            })?;
            buffered_invoices.push((payment_hash, inv.invoice_address));
        }
        // 9th invoice created before crashing SDK-0 to prove per-tenant cap=8 rejects the 9th delivery!
        let overflow_pre = Hash256::from([0xb9; 32]);
        let overflow_hash: Hash256 = HashAlgorithm::CkbHash.hash(overflow_pre).into();
        let overflow_inv = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 200 * 100_000_000,
            payment_hash: overflow_hash,
            preimage: overflow_pre,
            reply,
        })?;

        self.runtime.crash_wallet(0);
        self.dos_evict_tenant_when_idle(&tenant_0)?;

        for (payment_hash, invoice) in &buffered_invoices {
            let sent = self.pay(
                0,
                SendPaymentCommand {
                    invoice: Some(invoice.clone()),
                    ..Default::default()
                },
            )?;
            ensure!(sent == *payment_hash);
        }

        self.until(
            "all 8 offline SDK-0 deliveries buffered as Deferred on LSP",
            |s| {
                let all_deferred = buffered_invoices.iter().all(|(hash, _)| {
                    s.dos_lsp_delivery_now(*hash)
                        .is_some_and(|d| matches!(d.status, LspPaymentDeliveryStatus::Deferred))
                });
                Ok(all_deferred.then_some(()))
            },
        )?;
        let res_buffered = self.runtime.sample_resources()?;
        ensure!(
            res_buffered.lsp_pending_deliveries == 8,
            "unexpected lsp_pending_deliveries={} during offline buffer flood (expected 8)",
            res_buffered.lsp_pending_deliveries
        );
        self.coverage.hit("dos_lsp_offline_buffer_flood");

        let max_deadline = buffered_invoices
            .iter()
            .filter_map(|(hash, _)| self.dos_lsp_delivery_now(*hash).map(|d| d.buffer_deadline))
            .max()
            .context("missing buffer_deadline on Deferred deliveries")?;

        // While SDK-0's 8 deliveries sit buffered at full per-tenant quota, honest online SDK-1 must settle promptly.
        let p_honest_2 =
            self.settle_inbound_tenant_payment(1, &tenant_1, 350 * 100_000_000, 0x23)?;
        tracked_payments.push((Endpoint::Public(0), p_honest_2));
        audited_payments.push((
            Endpoint::Public(0),
            Endpoint::Tenant(tenant_1.clone()),
            p_honest_2,
        ));
        tracked_deliveries.push(p_honest_2);

        // Send 9th payment while SDK-0 is at max_pending_deliveries_per_tenant=8 -> must fail immediately!
        let sent_overflow = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(overflow_inv.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_overflow == overflow_hash);
        self.until(
            "9th buffered payment rejected by per-tenant delivery quota=8",
            |s| {
                Ok(
                    (s.runtime.payment_status(0, overflow_hash) == Some(PaymentStatus::Failed))
                        .then_some(()),
                )
            },
        )?;
        ensure!(
            self.dos_lsp_delivery_now(overflow_hash)
                .is_none_or(|d| !matches!(
                    d.status,
                    LspPaymentDeliveryStatus::Deferred | LspPaymentDeliveryStatus::InFlight
                )),
            "9th delivery bypassed max_pending_deliveries_per_tenant=8"
        );
        tracked_payments.push((Endpoint::Public(0), overflow_hash));
        audited_payments.push((
            Endpoint::Public(0),
            Endpoint::Tenant(tenant_0.clone()),
            overflow_hash,
        ));
        self.coverage.hit("dos_lsp_delivery_quota_enforced");

        // Advance virtual clock past buffer_deadline and assert all 8 expire cleanly.
        self.advance_clock_past(max_deadline);
        self.until(
            "all 8 buffered SDK-0 deliveries expire cleanly on payer 0 and LSP",
            |s| {
                let all_failed = buffered_invoices.iter().all(|(hash, _)| {
                    let payer_failed =
                        s.runtime.payment_status(0, *hash) == Some(PaymentStatus::Failed);
                    let delivery_failed = s.dos_lsp_delivery_now(*hash).is_some_and(|d| {
                        matches!(d.status, LspPaymentDeliveryStatus::Failed { .. })
                    });
                    payer_failed && delivery_failed
                });
                Ok(all_failed.then_some(()))
            },
        )?;
        self.wait_payment_actor(0)?;
        for &(hash, _) in &buffered_invoices {
            tracked_payments.push((Endpoint::Public(0), hash));
            audited_payments.push((
                Endpoint::Public(0),
                Endpoint::Tenant(tenant_0.clone()),
                hash,
            ));
            tracked_deliveries.push(hash);
        }

        // Bring SDK-0 back online, ensure active via admin JSON-RPC, and audit delivery RPC.
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;
        let _ = self.dos_admin_rpc(
            "lsp_ensure_tenant",
            json!([{"tenant_id": tenant_0.as_str()}]),
        )?;
        let delivery: JsonLspPaymentDelivery = serde_json::from_value(self.dos_admin_rpc(
            "lsp_get_payment_delivery",
            json!([{"payment_hash": p_honest_1}]),
        )?)?;
        ensure!(
            Hash256::from(delivery.payment_hash) == p_honest_1,
            "unexpected lsp_get_payment_delivery response: {delivery:?}"
        );
        self.wait_tenant_channel_online(&tenant_0, ch_0)?;
        self.wait_tenant_idle(&tenant_0)?;
        self.wait_tenant_idle(&tenant_1)?;

        // Seed 3 real outbound payments from the LSP public node to Public A so `list_payments`
        // cursor/effective-status pagination (`bug-9a276865`) spans multiple real pages!
        let payer_a_key = fnn::fiber::Privkey::from([1u8; 32]);
        for idx in 0..3u8 {
            let pre = Hash256::from([0xe1 + idx; 32]);
            let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
            let inv = InvoiceBuilder::new(Currency::Fibd)
                .amount(Some(10_000 + u128::from(idx)))
                .payment_preimage(pre)
                .payment_secret(Hash256::from([0xe8 + idx; 32]))
                .payee_pub_key(payer_a_key.pubkey().into())
                .build_with_sign(|msg| {
                    secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &payer_a_key.0)
                })?;
            self.runtime
                .store(0)?
                .insert_invoice(inv.clone(), Some(pre))?;
            let sent = self.pay(
                lsp_node,
                SendPaymentCommand {
                    invoice: Some(inv.to_string()),
                    max_fee_rate: Some(20_000),
                    ..Default::default()
                },
            )?;
            ensure!(sent == hash);
            self.until(
                "seeded LSP outbound payment settles for list_payments pagination",
                |s| {
                    Ok(
                        (s.runtime.payment_status(lsp_node, hash) == Some(PaymentStatus::Success))
                            .then_some(()),
                    )
                },
            )?;
        }
        self.wait_payment_actor(lsp_node)?;

        // Exercise `list_payments` cursor/effective-status pagination (`bug-9a276865`) across
        // public node payments via real `PaymentRpcServerImpl` on the LSP node.
        let page1 = self.dos_admin_rpc("list_payments", json!([{"limit": "0x2"}]))?;
        let p1_arr = page1
            .get("payments")
            .and_then(|v| v.as_array())
            .context("list_payments missing payments array")?;
        ensure!(
            p1_arr.len() == 2,
            "list_payments expected 2 entries on page 1, got {}: {page1}",
            p1_arr.len()
        );
        let cursor = page1
            .get("last_cursor")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .context("list_payments missing non-empty last_cursor")?;
        let page2 =
            self.dos_admin_rpc("list_payments", json!([{"limit": "0x2", "after": cursor}]))?;
        let ids1: std::collections::BTreeSet<String> = p1_arr
            .iter()
            .filter_map(|p| {
                p.get("payment_hash")
                    .and_then(|h| h.as_str())
                    .map(str::to_owned)
            })
            .collect();
        let ids2: std::collections::BTreeSet<String> = page2["payments"]
            .as_array()
            .context("list_payments page2 missing payments array")?
            .iter()
            .filter_map(|p| {
                p.get("payment_hash")
                    .and_then(|h| h.as_str())
                    .map(str::to_owned)
            })
            .collect();
        ensure!(
            ids1.is_disjoint(&ids2),
            "list_payments pagination returned overlapping hashes: p1={ids1:?} p2={ids2:?}"
        );
        self.coverage.hit("dos_lsp_list_payments_paginated");

        let res_after = self.runtime.sample_resources_exact()?;
        ResourceLimits {
            max_steps: Some(15_000),
            max_lsp_pending_deliveries: Some(0),
            max_lsp_registered_tenants: Some(3),
            max_lsp_active_tenants: Some(2),
            max_store_row_growth: Some(2_000),
            max_store_byte_growth: Some(16 * 1024 * 1024),
            ..Default::default()
        }
        .check(&res_before, &res_after)?;

        LivenessOracle::assert_converged(&self.runtime, &tracked_payments, &tracked_deliveries)?;
        ConsistencyOracle::audit(&self.runtime, &audited_payments, &[])?;
        self.verify_lsp_indexes(&[0, lsp_node], &[tenant_0, tenant_1, tenant_2])?;
        self.runtime.note("lsp_rpc_and_buffer_dos passed");
        Ok(())
    }

    fn assert_sibling_payment(
        &mut self,
        sib_channel: &Hash256,
        amount: u128,
        tag: u8,
    ) -> Result<Hash256> {
        let start_steps = self.runtime.step_count;
        let preimage = Hash256::from([tag; 32]);
        let payee_key = Privkey::from([3; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_preimage(preimage)
            .payment_secret(Hash256::from([tag.wrapping_add(0x40); 32]))
            .payee_pub_key(self.runtime.peers[2].into())
            .build_with_sign(|message| SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0))?;
        let payment_hash = *invoice.payment_hash();
        let invoice_str = invoice.to_string();
        let mut add_reply = self.runtime.request(2, |reply| {
            FiberActorCommand::AddInvoice(invoice, Some(preimage), reply)
        })?;
        self.until("sibling probe invoice added on honest node 2", |_| {
            receive(&mut add_reply)?.transpose().map_err(Into::into)
        })?;

        let sent = self.pay(
            1,
            SendPaymentCommand {
                invoice: Some(invoice_str),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);

        self.until("sibling 1-2 probe payment settles cleanly", |s| {
            let status_ok =
                s.runtime.payment_status(1, payment_hash) == Some(PaymentStatus::Success);
            let paid_ok = s.runtime.store(2)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Paid);
            let drained = s.runtime.link(1, 2)
                && [1, 2].into_iter().all(|node| {
                    s.runtime.channel(node, sib_channel).is_some_and(|state| {
                        state.state == ChannelState::ChannelReady
                            && state.connectivity_state == ChannelConnectivityState::Online
                            && !state.tlc_state.waiting_ack
                            && state.tlc_state.all_tlcs().next().is_none()
                    })
                });
            Ok((status_ok && paid_ok && drained).then_some(()))
        })?;
        self.wait_payment_actor(1)?;

        let elapsed_steps = self.runtime.step_count.saturating_sub(start_steps);
        ensure!(
            elapsed_steps <= SIBLING_PAYMENT_STEP_BOUND,
            "sibling probe payment {payment_hash} starved: took {elapsed_steps} steps (limit {SIBLING_PAYMENT_STEP_BOUND})"
        );
        self.runtime.note(format_args!(
            "sibling 1->2 probe payment {payment_hash} settled in {elapsed_steps} steps"
        ));
        Ok(payment_hash)
    }

    fn settle_inbound_tenant_payment(
        &mut self,
        wallet: usize,
        tenant_id: &TenantId,
        amount: u128,
        tag: u8,
    ) -> Result<Hash256> {
        let start_steps = self.runtime.step_count;
        let preimage = Hash256::from([tag; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let inv = self.wallet_call(wallet, |reply| WalletCommand::CreateHoldInvoice {
            amount,
            payment_hash,
            preimage,
            reply,
        })?;
        let sent = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(inv.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);
        self.until("inbound tenant hold invoice received", |s| {
            let status = s
                .wallet_invoice_status_from_store(tenant_id, payment_hash)
                .unwrap_or(None);
            Ok((status == Some(CkbInvoiceStatus::Received)).then_some(()))
        })?;
        self.wallet_call(wallet, |reply| WalletCommand::SettleInvoice {
            payment_hash,
            preimage,
            reply,
        })?;
        self.until("inbound tenant payment settled cleanly", |s| {
            let payer_ok =
                s.runtime.payment_status(0, payment_hash) == Some(PaymentStatus::Success);
            let delivery_ok = s
                .dos_lsp_delivery_now(payment_hash)
                .is_some_and(|d| matches!(d.status, LspPaymentDeliveryStatus::Succeeded));
            let paid_ok = s
                .wallet_invoice_status_from_store(tenant_id, payment_hash)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Paid);
            Ok((payer_ok && delivery_ok && paid_ok).then_some(()))
        })?;
        self.wait_payment_actor(0)?;
        self.wait_tenant_idle(tenant_id)?;

        let elapsed_steps = self.runtime.step_count.saturating_sub(start_steps);
        ensure!(
            elapsed_steps <= SIBLING_PAYMENT_STEP_BOUND,
            "inbound payment {payment_hash} to {} starved: took {elapsed_steps} steps (limit {SIBLING_PAYMENT_STEP_BOUND})",
            WALLET_HOSTS[wallet]
        );
        self.runtime.note(format_args!(
            "inbound payment {payment_hash} to {} settled in {elapsed_steps} steps",
            WALLET_HOSTS[wallet]
        ));
        Ok(payment_hash)
    }

    fn dos_admin_rpc(
        &mut self,
        method: &'static str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.dos_admin_rpc_raw(method, params)
    }

    fn dos_admin_rpc_raw(
        &mut self,
        method: &'static str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let caller = (0..self.runtime.wallets.borrow().len())
            .find(|&idx| self.runtime.wallets.borrow()[idx].online)
            .context("no online wallet host available to transport admin JSON-RPC")?;
        self.wallet_call(caller, |reply| WalletCommand::AdminRpc {
            method,
            params,
            reply,
        })
    }

    fn dos_lsp_delivery_now(&self, payment_hash: Hash256) -> Option<LspPaymentDelivery> {
        let lsp_node = self.lsp_node().ok()?;
        let store = self.runtime.store(lsp_node).ok()?;
        let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
        let mut list = lsp_store
            .list_lsp_payment_deliveries_by_payment_hash(&payment_hash)
            .ok()?;
        list.sort_by_key(|d| (!d.status.is_final(), d.updated_at));
        list.pop()
    }

    fn dos_evict_tenant_when_idle(&mut self, tenant_id: &TenantId) -> Result<()> {
        self.wait_tenant_idle(tenant_id)?;
        for _ in 0..50 {
            let status: LspTenantStatus = serde_json::from_value(self.dos_admin_rpc(
                "lsp_evict_tenant",
                json!([{"tenant_id": tenant_id.as_str()}]),
            )?)?;
            if matches!(status.runtime_status, LspTenantRuntimeStatus::Cold) {
                return Ok(());
            }
            self.step()?;
        }
        anyhow::bail!("timed out evicting hosted tenant {tenant_id}")
    }
}
