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
        let max_read_ops_growth = res_after
            .sqlite_read_ops
            .iter()
            .map(|(&n, &after)| {
                after.saturating_sub(res_before.sqlite_read_ops.get(&n).copied().unwrap_or(0))
            })
            .max()
            .unwrap_or(0);
        let max_logical_reads_growth = res_after
            .store_logical_reads
            .iter()
            .map(|(&n, &after)| {
                after.saturating_sub(res_before.store_logical_reads.get(&n).copied().unwrap_or(0))
            })
            .max()
            .unwrap_or(0);
        self.runtime.note(format_args!(
            "peer_protocol_dos_and_flood max_sqlite_read_ops_growth={max_read_ops_growth} max_store_logical_reads_growth={max_logical_reads_growth}"
        ));
        ResourceLimits {
            max_steps: Some(15_000),
            max_open_channels: Some(4),
            max_pending_channels: Some(OPEN_CHANNEL_PER_PEER_CAP + 4),
            max_actor_children: Some(32),
            max_store_row_growth: Some(2_000),
            max_store_byte_growth: Some(16 * 1024 * 1024),
            max_sqlite_read_ops: Some(10_000),
            max_store_logical_reads: Some(50_000),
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

        // Confirm max_active_tenants=2 is actively enforced via real admin JSON-RPC
        // (`lsp_ensure_tenant`): activating cold SDK-2 automatically LRU-evicts an idle slot so
        // `active_tenants` remains capped at 2, then restore SDK-0 & SDK-1 active.
        self.wait_tenant_idle(&tenant_0)?;
        self.wait_tenant_idle(&tenant_1)?;
        let _ = self.dos_admin_rpc(
            "lsp_ensure_tenant",
            json!([{"tenant_id": tenant_2.as_str()}]),
        )?;
        let status: LspServiceStatus =
            serde_json::from_value(self.dos_admin_rpc("lsp_get_status", json!([]))?)?;
        ensure!(
            status.active_tenants == 2 && status.registered_tenants == 3,
            "unexpected lsp_get_status: {status:?}"
        );
        let _ = self.dos_admin_rpc(
            "lsp_ensure_tenant",
            json!([{"tenant_id": tenant_1.as_str()}]),
        )?;
        let _ = self.dos_admin_rpc(
            "lsp_ensure_tenant",
            json!([{"tenant_id": tenant_0.as_str()}]),
        )?;
        self.wait_tenant_channel_online(&tenant_0, ch_0)?;
        self.wait_tenant_channel_online(&tenant_1, ch_1)?;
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
            unauth_notif.trim().is_empty()
                || unauth_notif.trim() == "null"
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
        let max_read_ops_growth = res_after
            .sqlite_read_ops
            .iter()
            .map(|(&n, &after)| {
                after.saturating_sub(res_before.sqlite_read_ops.get(&n).copied().unwrap_or(0))
            })
            .max()
            .unwrap_or(0);
        let max_logical_reads_growth = res_after
            .store_logical_reads
            .iter()
            .map(|(&n, &after)| {
                after.saturating_sub(res_before.store_logical_reads.get(&n).copied().unwrap_or(0))
            })
            .max()
            .unwrap_or(0);
        self.runtime.note(format_args!(
            "lsp_rpc_and_buffer_dos max_sqlite_read_ops_growth={max_read_ops_growth} max_store_logical_reads_growth={max_logical_reads_growth}"
        ));
        ResourceLimits {
            max_steps: Some(15_000),
            max_lsp_pending_deliveries: Some(0),
            max_lsp_registered_tenants: Some(3),
            max_lsp_active_tenants: Some(2),
            max_store_row_growth: Some(2_000),
            max_store_byte_growth: Some(16 * 1024 * 1024),
            max_sqlite_read_ops: Some(20_000),
            max_store_logical_reads: Some(100_000),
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

    /// Deterministic RED->GREEN regression suite for NET-01, NET-02, NET-03, NET-04, and NET-05:
    /// - NET-01: Global ChannelUpdateLimiter exhaustion must not drop honest peer updates or ban honest peers.
    /// - NET-02: BroadcastMessagesFilter(Cursor::max()) must not bypass ban disconnection, and banned peers'
    ///   gossip messages must be dropped at GossipMessageReceived ingress.
    /// - NET-03: ChannelAnnouncement signatures must be verified before CKB RPC calls, and messages_to_be_saved
    ///   must be bounded across all broadcast message types.
    /// - NET-04: ChannelAnnouncement verification must enforce FundingLock code_hash/hash_type and live-cell status.
    /// - NET-05: handle_remote_channel_shutdown must not panic on a 1-output closing tx with < 20-byte lock args.
    pub(super) fn gossip_net_security_regressions(&mut self) -> Result<()> {
        use ckb_types::core::{ScriptHashType, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint, Script};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::network::{
            NetworkActorMessage, PeerDisconnectReason, PublicNetworkCommand,
        };
        use fnn::fiber::types::{
            BroadcastMessage, BroadcastMessagesFilter, BroadcastMessagesFilterResult,
            ChannelAnnouncement, ChannelUpdate, ChannelUpdateChannelFlags,
            ChannelUpdateMessageFlags, Cursor,
        };
        use fnn::fiber::{Pubkey, SchnorrSignature};
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedChainClientHook, SimulatedGossipTransport, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex, RwLock};
        use std::time::Duration;

        struct NoopSupervisor;
        #[async_trait::async_trait]
        impl Actor for NoopSupervisor {
            type Msg = ();
            type State = ();
            type Arguments = ();

            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
        }

        struct NoopGossipTransport;
        impl SimulatedGossipTransport for NoopGossipTransport {
            fn send_gossip(
                &self,
                _session_id: TentacleSessionId,
                _message: GossipMessage,
            ) -> fnn::Result<()> {
                Ok(())
            }
        }

        struct DisconnectCollector {
            disconnects: Arc<Mutex<Vec<(Pubkey, PeerDisconnectReason)>>>,
        }

        #[async_trait::async_trait]
        impl Actor for DisconnectCollector {
            type Msg = NetworkActorMessage;
            type State = ();
            type Arguments = ();

            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }

            async fn handle(
                &self,
                _myself: ActorRef<Self::Msg>,
                message: Self::Msg,
                _state: &mut Self::State,
            ) -> std::result::Result<(), ActorProcessingErr> {
                if let NetworkActorMessage::PublicCommand(PublicNetworkCommand::DisconnectPeer(
                    peer,
                    reason,
                    reply,
                )) = message
                {
                    self.disconnects.lock().unwrap().push((peer, reason));
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                }
                Ok(())
            }
        }

        #[derive(Debug)]
        struct CountingChainHook {
            get_tx_calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl SimulatedChainClientHook for CountingChainHook {
            async fn before_client_request(&self, request: &'static str) -> anyhow::Result<()> {
                if request == "get_transaction" {
                    self.get_tx_calls.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;
        let tick_rt = |rt: &tokio::runtime::Runtime, dur: Duration| {
            rt.block_on(async {
                tokio::task::yield_now().await;
                tokio::time::sleep(dur).await;
                tokio::task::yield_now().await;
            });
        };

        let gossip_dir = self.runtime.storage_root.join("gossip-net-sec");
        std::fs::create_dir_all(&gossip_dir).context("create gossip_dir")?;
        let _disk = crate::sqlite_vfs::SimulatedDisk::new_in_memory(&gossip_dir)
            .map_err(|e| anyhow::anyhow!(e))?;
        let store =
            open_store_with_migration(&gossip_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!("open_store_with_migration failed: {e}"))?;
        let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
        let get_tx_calls = Arc::new(AtomicUsize::new(0));
        let mut chain_client = MockCkbChainClient::new(mock_chain_state.clone());
        chain_client.simulation_hook = Some(Arc::new(CountingChainHook {
            get_tx_calls: get_tx_calls.clone(),
        }));
        let disconnects = Arc::new(Mutex::new(Vec::new()));

        let victim_key = Privkey::from([0x11; 32]);
        let victim_pk = victim_key.pubkey();
        let attacker_pk = Privkey::from([0x22; 32]).pubkey();
        let honest_pk = Privkey::from([0x33; 32]).pubkey();
        let bypass_attacker_pk = Privkey::from([0x44; 32]).pubkey();
        let rpc_attacker_pk = Privkey::from([0x55; 32]).pubkey();

        let (_sup, _sup_h, _probe, _probe_h, _chain_actor, _chain_h, _svc, handle) =
            rt.block_on(async {
                let (sup, sup_h) = Actor::spawn(None, NoopSupervisor, ()).await?;
                let (probe, probe_h) = Actor::spawn(
                    None,
                    DisconnectCollector {
                        disconnects: disconnects.clone(),
                    },
                    (),
                )
                .await?;
                let (chain_actor, chain_h) = Actor::spawn(
                    None,
                    MockChainActor::new(),
                    (None, mock_chain_state.clone()),
                )
                .await?;
                let cfg = GossipConfig::simulation(
                    victim_pk,
                    Duration::from_millis(200),
                    GossipPolicyConfig::default(),
                );
                let (svc, handle) = GossipService::start_simulated(
                    cfg,
                    store.clone(),
                    chain_actor.clone(),
                    chain_client.clone(),
                    Some(probe.clone()),
                    sup.get_cell(),
                    Arc::new(NoopGossipTransport),
                )
                .await;
                Ok::<_, anyhow::Error>((
                    sup,
                    sup_h,
                    probe,
                    probe_h,
                    chain_actor,
                    chain_h,
                    svc,
                    handle,
                ))
            })?;

        let chain_hash = get_chain_hash();
        let now_ms = self.clock_ms();

        // =====================================================================
        // Probe 1 (NET-01): Global ChannelUpdateLimiter flood must not drop
        // honest peer's valid ChannelUpdates or ban the honest peer.
        // =====================================================================
        handle
            .peer_connected(attacker_pk, TentacleSessionId::from(10), false)
            .map_err(|e| anyhow::anyhow!(e))?;
        handle
            .peer_connected(honest_pk, TentacleSessionId::from(11), false)
            .map_err(|e| anyhow::anyhow!(e))?;
        tick_rt(&rt, Duration::from_millis(10));

        // Seed a known ChannelAnnouncement for honest_outpoint in victim's store.
        let ch_node1_key = Privkey::from([0x61; 32]);
        let ch_node2_key = Privkey::from([0x62; 32]);
        let ch_ckb_key = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x63; 32])?;
        let honest_outpoint = OutPoint::new(Hash256::from([0x71; 32]).into(), 0);
        let mut honest_ca = ChannelAnnouncement {
            node1_signature: None,
            node2_signature: None,
            ckb_signature: None,
            features: 0,
            chain_hash,
            channel_outpoint: honest_outpoint.clone(),
            node1_id: ch_node1_key.pubkey(),
            node2_id: ch_node2_key.pubkey(),
            ckb_key: ch_ckb_key.x_only_public_key().0,
            capacity: FUNDING_AMOUNT,
            udt_type_script: None,
        };
        let ca_msg = honest_ca.message_to_sign();
        honest_ca.node1_signature = Some(ch_node1_key.sign(ca_msg));
        honest_ca.node2_signature = Some(ch_node2_key.sign(ca_msg));
        honest_ca.ckb_signature = Some(SchnorrSignature(
            SECP256K1.sign_schnorr(&ca_msg, &ch_ckb_key),
        ));
        store.save_channel_announcement(now_ms.saturating_sub(1_000), honest_ca);

        // Attacker floods 51_000 fabricated ChannelUpdates with distinct unknown outpoints
        // (exceeding DEFAULT_GOSSIP_CHANNEL_UPDATE_MAX_TRACKED_KEYS = 50_000).
        for batch in 0..51u32 {
            let mut msgs = Vec::with_capacity(1000);
            for i in 0..1000u32 {
                let id = batch * 1000 + i;
                let mut tx_bytes = [0u8; 32];
                tx_bytes[0] = 0xfa;
                tx_bytes[1..5].copy_from_slice(&id.to_le_bytes());
                let fake_cu = ChannelUpdate {
                    signature: None,
                    chain_hash,
                    channel_outpoint: OutPoint::new(Hash256::from(tx_bytes).into(), 0),
                    timestamp: now_ms.saturating_add(1),
                    message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                    channel_flags: ChannelUpdateChannelFlags::empty(),
                    tlc_expiry_delta: 3600,
                    tlc_minimum_value: 1000,
                    tlc_fee_proportional_millionths: 100,
                };
                msgs.push(BroadcastMessage::ChannelUpdate(fake_cu));
            }
            handle
                .receive_message(
                    attacker_pk,
                    GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                        messages: msgs,
                    }),
                )
                .map_err(|e| anyhow::anyhow!(e))?;
        }
        tick_rt(&rt, Duration::from_millis(50));

        // Honest peer now relays 5 valid ChannelUpdates for honest_outpoint.
        let mut last_honest_ts = 0u64;
        for step in 1..=5u64 {
            let ts = now_ms.saturating_add(step * 10);
            last_honest_ts = ts;
            let mut cu = ChannelUpdate {
                signature: None,
                chain_hash,
                channel_outpoint: honest_outpoint.clone(),
                timestamp: ts,
                message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                channel_flags: ChannelUpdateChannelFlags::empty(),
                tlc_expiry_delta: 3600,
                tlc_minimum_value: 1000,
                tlc_fee_proportional_millionths: 100 + step as u128,
            };
            cu.signature = Some(ch_node1_key.sign(cu.message_to_sign()));
            handle
                .receive_message(
                    honest_pk,
                    GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                        messages: vec![BroadcastMessage::ChannelUpdate(cu)],
                    }),
                )
                .map_err(|e| anyhow::anyhow!(e))?;
        }
        for _ in 0..20 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }

        {
            let recorded = disconnects.lock().unwrap();
            ensure!(
                !recorded.iter().any(|(pk, _)| *pk == honest_pk),
                "NET-01: honest peer was wrongfully banned/disconnected after attacker limiter flood: {recorded:?}"
            );
        }
        let saved_cu = store.get_latest_channel_update(&honest_outpoint, true);
        ensure!(
            saved_cu
                .as_ref()
                .is_some_and(|cu| cu.timestamp == last_honest_ts),
            "NET-01: honest peer's valid ChannelUpdate was dropped after attacker limiter flood (saved={saved_cu:?})"
        );
        self.coverage.hit("dos_gossip_net01_limiter_isolation");

        // =====================================================================
        // Probe 2 (NET-02): BroadcastMessagesFilter(Cursor::max()) must not
        // bypass ban disconnection, and banned peer's gossip must be dropped.
        // =====================================================================
        handle
            .peer_connected(bypass_attacker_pk, TentacleSessionId::from(12), false)
            .map_err(|e| anyhow::anyhow!(e))?;
        tick_rt(&rt, Duration::from_millis(10));

        // Attacker sends Cursor::max() to try to evict itself from peer_states.
        handle
            .receive_message(
                bypass_attacker_pk,
                GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                    chain_hash,
                    after_cursor: Cursor::max(),
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        tick_rt(&rt, Duration::from_millis(10));

        // Attacker now sends an oversized BroadcastMessagesFilterResult (1001 msgs -> immediate ban).
        let dummy_key = Privkey::from([0x77; 32]);
        let mut dummy_name = [0u8; 32];
        dummy_name[..5].copy_from_slice(b"net02");
        let dummy_na = BroadcastMessage::NodeAnnouncement(NodeAnnouncement::new_signed(
            AnnouncedNodeName(dummy_name),
            FeatureVector::default(),
            Vec::new(),
            &dummy_key,
            chain_hash,
            now_ms.saturating_add(50),
            0,
            UdtCfgInfos(Vec::new()),
            "0.0.0-net02".to_owned(),
        ));
        handle
            .receive_message(
                bypass_attacker_pk,
                GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                    messages: vec![dummy_na; 1001],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..10 {
            tick_rt(&rt, Duration::from_millis(20));
        }

        {
            let recorded = disconnects.lock().unwrap();
            ensure!(
                recorded.iter().any(|(pk, reason)| *pk == bypass_attacker_pk
                    && matches!(reason, PeerDisconnectReason::Banned)),
                "NET-02: BroadcastMessagesFilter(Cursor::max()) bypassed ban disconnection: {recorded:?}"
            );
        }

        // Even if banned peer continues sending a valid NodeAnnouncement, ingress ban gate must drop it.
        let post_ban_key = Privkey::from([0x78; 32]);
        let mut post_ban_name = [0u8; 32];
        post_ban_name[..7].copy_from_slice(b"postban");
        let post_ban_na = NodeAnnouncement::new_signed(
            AnnouncedNodeName(post_ban_name),
            FeatureVector::default(),
            Vec::new(),
            &post_ban_key,
            chain_hash,
            now_ms.saturating_add(60),
            0,
            UdtCfgInfos(Vec::new()),
            "0.0.0-postban".to_owned(),
        );
        handle
            .receive_message(
                bypass_attacker_pk,
                GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                    messages: vec![BroadcastMessage::NodeAnnouncement(post_ban_na)],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..20 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }
        ensure!(
            store
                .get_latest_node_announcement_timestamp(&post_ban_key.pubkey())
                .is_none(),
            "NET-02: banned peer's post-ban NodeAnnouncement was accepted instead of dropped at ingress"
        );
        self.coverage.hit("dos_gossip_net02_ban_gate");

        // =====================================================================
        // Probe 3 (NET-03 & NET-04):
        //  - NET-03a: Unauthenticated ChannelAnnouncement must NOT trigger CKB RPC.
        //  - NET-03b: messages_to_be_saved must be capped for NodeAnnouncement floods.
        //  - NET-04a: Wrong lock code_hash/hash_type ChannelAnnouncement must be rejected.
        //  - NET-04b: Spent/dead funding cell ChannelAnnouncement must be rejected.
        //  - Control: Valid live FundingLock ChannelAnnouncement must be accepted.
        // =====================================================================
        handle
            .peer_connected(rpc_attacker_pk, TentacleSessionId::from(13), false)
            .map_err(|e| anyhow::anyhow!(e))?;
        tick_rt(&rt, Duration::from_millis(10));

        // NET-03a: unsigned ChannelAnnouncement -> 0 get_transaction RPC calls.
        let unsigned_outpoint = OutPoint::new(Hash256::from([0x81; 32]).into(), 0);
        let unsigned_ca = ChannelAnnouncement {
            node1_signature: None,
            node2_signature: None,
            ckb_signature: None,
            features: 0,
            chain_hash,
            channel_outpoint: unsigned_outpoint,
            node1_id: ch_node1_key.pubkey(),
            node2_id: ch_node2_key.pubkey(),
            ckb_key: ch_ckb_key.x_only_public_key().0,
            capacity: FUNDING_AMOUNT,
            udt_type_script: None,
        };
        let rpc_before = get_tx_calls.load(Ordering::SeqCst);
        handle
            .receive_message(
                rpc_attacker_pk,
                GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                    messages: vec![BroadcastMessage::ChannelAnnouncement(unsigned_ca)],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..5 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(20));
        }
        let rpc_after = get_tx_calls.load(Ordering::SeqCst);
        ensure!(
            rpc_after == rpc_before,
            "NET-03: unsigned ChannelAnnouncement triggered {} CKB get_transaction RPC call(s) before signature verification",
            rpc_after - rpc_before
        );
        self.coverage.hit("dos_gossip_net03_pre_rpc_sig_check");

        // Helper to build a fully signed ChannelAnnouncement for an outpoint.
        let make_signed_ca = |outpoint: OutPoint, ckb_kp: &secp256k1::Keypair| {
            let mut ca = ChannelAnnouncement {
                node1_signature: None,
                node2_signature: None,
                ckb_signature: None,
                features: 0,
                chain_hash,
                channel_outpoint: outpoint,
                node1_id: ch_node1_key.pubkey(),
                node2_id: ch_node2_key.pubkey(),
                ckb_key: ckb_kp.x_only_public_key().0,
                capacity: 1_000 * 100_000_000,
                udt_type_script: None,
            };
            let msg = ca.message_to_sign();
            ca.node1_signature = Some(ch_node1_key.sign(msg));
            ca.node2_signature = Some(ch_node2_key.sign(msg));
            ca.ckb_signature = Some(SchnorrSignature(SECP256K1.sign_schnorr(&msg, ckb_kp)));
            ca
        };

        // Helper to insert a committed tx on MockChainState (bypassing script verification
        // for synthetic FundingLock / spent-cell test fixtures).
        let commit_mock_tx = |tx: ckb_types::core::TransactionView| {
            let hash: Hash256 = tx.hash().into();
            let mut st = mock_chain_state.write().unwrap();
            let block_num = st.txs.len() as u64 + 1;
            st.txs.insert(
                hash,
                fnn::ckb::client::GetTxResponse {
                    transaction: Some(tx),
                    tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                        block_num,
                        Hash256::from([0xbb; 32]).into(),
                        0,
                    ),
                },
            );
        };

        // NET-04a: Committed tx with matching pubkey_hash in lock.args, but WRONG code_hash.
        let ckb_kp_wrong = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x82; 32])?;
        let wrong_pubkey_hash =
            &HashAlgorithm::CkbHash.hash(ckb_kp_wrong.x_only_public_key().0.serialize())[0..20];
        let wrong_lock = Script::new_builder()
            .code_hash(Hash256::from([0x99; 32]))
            .hash_type(ScriptHashType::Type)
            .args(wrong_pubkey_hash.pack())
            .build();
        let wrong_lock_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(2_000 * 100_000_000u64)
                    .lock(wrong_lock)
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let wrong_lock_outpoint = OutPoint::new(wrong_lock_tx.hash(), 0);
        commit_mock_tx(wrong_lock_tx);

        // NET-04b: Committed tx with valid FundingLock, immediately SPENT by a second committed tx.
        let ckb_kp_spent = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x83; 32])?;
        let spent_pubkey_hash =
            &HashAlgorithm::CkbHash.hash(ckb_kp_spent.x_only_public_key().0.serialize())[0..20];
        let spent_lock = get_script_by_contract(Contract::FundingLock, spent_pubkey_hash);
        let spent_funding_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(2_000 * 100_000_000u64)
                    .lock(spent_lock)
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let spent_outpoint = OutPoint::new(spent_funding_tx.hash(), 0);
        commit_mock_tx(spent_funding_tx);
        let spend_tx = TransactionBuilder::default()
            .input(CellInput::new(spent_outpoint.clone(), 0))
            .output(
                CellOutput::new_builder()
                    .capacity(1_999 * 100_000_000u64)
                    .lock(Script::default())
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        commit_mock_tx(spend_tx);

        // Control: Committed tx with valid FundingLock that remains LIVE.
        let ckb_kp_live = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x84; 32])?;
        let live_pubkey_hash =
            &HashAlgorithm::CkbHash.hash(ckb_kp_live.x_only_public_key().0.serialize())[0..20];
        let live_lock = get_script_by_contract(Contract::FundingLock, live_pubkey_hash);
        let live_funding_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(2_000 * 100_000_000u64)
                    .lock(live_lock)
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let live_outpoint = OutPoint::new(live_funding_tx.hash(), 0);
        commit_mock_tx(live_funding_tx);

        let ca_wrong_lock = make_signed_ca(wrong_lock_outpoint.clone(), &ckb_kp_wrong);
        let ca_spent = make_signed_ca(spent_outpoint.clone(), &ckb_kp_spent);
        let ca_live = make_signed_ca(live_outpoint.clone(), &ckb_kp_live);

        handle
            .receive_message(
                honest_pk,
                GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                    messages: vec![
                        BroadcastMessage::ChannelAnnouncement(ca_wrong_lock),
                        BroadcastMessage::ChannelAnnouncement(ca_spent),
                        BroadcastMessage::ChannelAnnouncement(ca_live),
                    ],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..20 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }

        ensure!(
            store
                .get_latest_channel_announcement(&wrong_lock_outpoint)
                .is_none(),
            "NET-04: phantom ChannelAnnouncement with wrong FundingLock code_hash was accepted"
        );
        ensure!(
            store
                .get_latest_channel_announcement(&spent_outpoint)
                .is_none(),
            "NET-04: phantom ChannelAnnouncement referencing spent/dead cell was accepted"
        );
        ensure!(
            store
                .get_latest_channel_announcement(&live_outpoint)
                .is_some(),
            "NET-04 control: valid live FundingLock ChannelAnnouncement was rejected"
        );
        self.coverage.hit("dos_gossip_net04_funding_lock_live_cell");

        // NET-03b: Unbounded messages_to_be_saved cap for NodeAnnouncement flood.
        // Flood 3000 distinct NodeAnnouncements from a fresh peer without ticking maintenance;
        // per-peer cap must reject overflow and ban the flooding peer.
        let backlog_attacker_pk = Privkey::from([0x56; 32]).pubkey();
        handle
            .peer_connected(backlog_attacker_pk, TentacleSessionId::from(14), false)
            .map_err(|e| anyhow::anyhow!(e))?;
        tick_rt(&rt, Duration::from_millis(10));
        for batch in 0..3u32 {
            let mut msgs = Vec::with_capacity(1000);
            for i in 0..1000u32 {
                let id = batch * 1000 + i + 1;
                let mut kb = [0u8; 32];
                kb[0] = 0xc0;
                kb[1..5].copy_from_slice(&id.to_le_bytes());
                let k = Privkey::from(kb);
                let mut nm = [0u8; 32];
                nm[..4].copy_from_slice(b"blk-");
                let na = NodeAnnouncement::new_signed(
                    AnnouncedNodeName(nm),
                    FeatureVector::default(),
                    Vec::new(),
                    &k,
                    chain_hash,
                    now_ms.saturating_add(100 + u64::from(id)),
                    0,
                    UdtCfgInfos(Vec::new()),
                    "0.0.0-blk".to_owned(),
                );
                msgs.push(BroadcastMessage::NodeAnnouncement(na));
            }
            handle
                .receive_message(
                    backlog_attacker_pk,
                    GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                        messages: msgs,
                    }),
                )
                .map_err(|e| anyhow::anyhow!(e))?;
        }
        for _ in 0..10 {
            tick_rt(&rt, Duration::from_millis(20));
        }
        {
            let recorded = disconnects.lock().unwrap();
            ensure!(
                recorded
                    .iter()
                    .any(|(pk, reason)| *pk == backlog_attacker_pk
                        && matches!(reason, PeerDisconnectReason::Banned)),
                "NET-03: NodeAnnouncement backlog flood (3000 pending messages) was not capped/banned: {recorded:?}"
            );
        }
        self.coverage.hit("dos_gossip_net03_pending_backlog_cap");

        // =====================================================================
        // Probe 4 (NET-05): handle_remote_channel_shutdown must not panic on a
        // 1-output committed tx spending the funding outpoint with <20-byte lock args.
        // =====================================================================
        let edge = self.public_edge(0, 1, FUNDING_AMOUNT, 0)?;
        let channel_id = edge.channel;
        let state_1 = self
            .runtime
            .channel(1, &channel_id)
            .context("missing channel state on node 1")?;
        let funding_outpoint = state_1
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint on node 1")?;

        // Craft a 1-output tx spending funding_outpoint whose lock args has length 0 (< 20 bytes).
        let short_args_lock = Script::new_builder()
            .code_hash(Hash256::from([0xaa; 32]))
            .hash_type(ScriptHashType::Type)
            .args(Bytes::default())
            .build();
        let short_args_close_tx = TransactionBuilder::default()
            .input(CellInput::new(funding_outpoint, 0))
            .output(
                CellOutput::new_builder()
                    .capacity(FUNDING_AMOUNT as u64)
                    .lock(short_args_lock)
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        self.runtime
            .chain
            .inject_committed_tx_unchecked(short_args_close_tx);

        // Trigger CheckChannelsShutdown on node 1 so handle_remote_channel_shutdown inspects the tx.
        {
            let slots = self.runtime.nodes.borrow();
            let actor = &slots[1].node.as_ref().expect("node 1 alive").actor;
            crate::host::send(
                actor,
                NetworkActorMessage::new_command(FiberActorCommand::CheckChannelsShutdown),
            )?;
        }
        for _ in 0..20 {
            self.step()?;
        }
        ensure!(
            self.runtime.node_available(1),
            "NET-05: node 1 NetworkActor crashed/panicked on short-args remote shutdown tx"
        );
        self.coverage.hit("dos_net05_short_args_shutdown_no_panic");
        self.runtime
            .note("gossip_net_security_regressions (NET-01..NET-05) passed");
        Ok(())
    }

    /// Deterministic DST regression scenario for NET-06, NET-07, and TM-03:
    /// - Probe 1 (NET-06): Inbound peer budget must evict newest/least-established inbound
    ///   no-channel peers (preserving older honest inbound peers) and clean up `p2p_peers` /
    ///   `p2p_peer_features` without leaking on `PeerDisconnected`.
    /// - Probe 2 (NET-07): 5 Sybil peers flooding 20 unaccepted zero-fund `OpenChannelV2` offers
    ///   each (100 total) must stay bounded below half of `pending_channels_number_limit` and must
    ///   not block an honest peer from immediately opening a legitimate channel (no TTL wait).
    /// - Probe 3 (TM-03): Signed `ChannelUpdate` with `tlc_fee_proportional_millionths = 2^64`
    ///   must be rejected by `verify_channel_update` and `ChannelUpdateInfo::from` must saturate
    ///   to `u64::MAX` rather than truncating to `0`.
    pub(super) fn network_types_security_regressions(&mut self) -> Result<()> {
        use ckb_types::core::TransactionBuilder;
        use ckb_types::packed::{Bytes, CellOutput, OutPoint, Script};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::config::FiberConfig;
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::graph::NetworkGraph;
        use fnn::fiber::network::{
            NetworkActor, NetworkActorMessage, NetworkActorStartArguments, NetworkServiceEvent,
            OpenChannelCommand, PeerConnectSource, PublicNetworkCommand,
        };
        use fnn::fiber::types::{
            BroadcastMessage, BroadcastMessagesFilterResult, ChannelAnnouncement, ChannelUpdate,
            ChannelUpdateChannelFlags, ChannelUpdateMessageFlags,
        };
        use fnn::fiber::{Pubkey, SchnorrSignature};
        use fnn::fiber_types::ChannelUpdateInfo;
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedGossipTransport, TaskTracker, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use std::sync::{Arc, RwLock};
        use std::time::Duration;

        struct NoopSupervisor;
        #[async_trait::async_trait]
        impl Actor for NoopSupervisor {
            type Msg = ();
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
        }

        struct NoopGossipTransport;
        impl SimulatedGossipTransport for NoopGossipTransport {
            fn send_gossip(
                &self,
                _session_id: TentacleSessionId,
                _message: GossipMessage,
            ) -> fnn::Result<()> {
                Ok(())
            }
        }

        fn tick_rt(rt: &tokio::runtime::Runtime, dur: Duration) {
            rt.block_on(async {
                tokio::time::sleep(dur).await;
            });
        }

        let mut failures: Vec<String> = Vec::new();

        // =====================================================================
        // Probe 1 (NET-06): Inbound peer eviction order + no p2p_peers leak.
        // =====================================================================
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build current_thread runtime for NET-06")?;
            let tmp = tempfile::tempdir().context("NET-06 tempdir")?;

            struct LoopbackNode {
                pubkey: Pubkey,
                addr: fnn::fiber::Multiaddr,
                actor: ActorRef<NetworkActorMessage>,
                _rx: tokio::sync::mpsc::Receiver<NetworkServiceEvent>,
                tracker: TaskTracker,
            }

            let spawn_node = |rt: &tokio::runtime::Runtime,
                              dir: &std::path::Path,
                              max_inbound: Option<usize>|
             -> Result<LoopbackNode> {
                rt.block_on(async {
                    std::fs::create_dir_all(dir)?;
                    let store = open_store_with_migration(
                        dir,
                        true,
                        0,
                        Box::new(|_| true),
                        Box::new(|_| {}),
                    )
                    .map_err(|e| anyhow::anyhow!("open store failed: {e}"))?;
                    let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
                    let chain_client = MockCkbChainClient::new(mock_chain_state.clone());
                    let (chain_actor, _chain_h) =
                        Actor::spawn(None, MockChainActor::new(), (None, mock_chain_state)).await?;
                    let mut config = FiberConfig::default();
                    config.set_base_dir(dir.to_path_buf());
                    config.configure_simulation_loopback(max_inbound);
                    let kp = config.read_or_generate_secret_key()?;
                    let pubkey: Pubkey =
                        Privkey::from(<[u8; 32]>::try_from(kp.as_ref()).expect("32-byte key"))
                            .pubkey();
                    let network_graph = Arc::new(tokio::sync::RwLock::new(NetworkGraph::new(
                        store.clone(),
                        pubkey,
                        false,
                    )));
                    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(256);
                    let tracker = TaskTracker::new();
                    let (actor, _handle) = Actor::spawn(
                        None,
                        NetworkActor::new(
                            event_tx,
                            chain_actor,
                            store,
                            None,
                            network_graph,
                            chain_client,
                        ),
                        NetworkActorStartArguments {
                            config,
                            tracker: tracker.clone(),
                            default_shutdown_script: Script::default(),
                        },
                    )
                    .await?;
                    let listening_addr = tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            match event_rx.recv().await {
                                Some(NetworkServiceEvent::NetworkStarted(_, addrs, _)) => {
                                    let first = addrs
                                        .first()
                                        .context("NetworkStarted had empty listening_addrs")?;
                                    return Ok::<_, anyhow::Error>(first.clone());
                                }
                                Some(_) => continue,
                                None => anyhow::bail!("event channel closed before NetworkStarted"),
                            }
                        }
                    })
                    .await
                    .context("timed out waiting for NetworkStarted")??;
                    Ok(LoopbackNode {
                        pubkey,
                        addr: listening_addr,
                        actor,
                        _rx: event_rx,
                        tracker,
                    })
                })
            };

            let target = spawn_node(&rt, &tmp.path().join("target"), Some(2))?;
            let target_pk = target.pubkey;
            let target_addr = target.addr;
            let target_actor = target.actor;
            let target_tracker = target.tracker;
            let mut peer_pks = Vec::with_capacity(4);
            let mut peer_actors = Vec::with_capacity(4);
            let mut peer_trackers = Vec::with_capacity(4);
            for i in 0..4usize {
                let peer = spawn_node(&rt, &tmp.path().join(format!("peer-{i}")), Some(10))?;
                peer_pks.push(peer.pubkey);
                peer_actors.push(peer.actor);
                peer_trackers.push(peer.tracker);
            }

            // Connect peers 0, 1, 2, 3 sequentially to target (max_inbound_peers = 2).
            for (idx, peer_actor) in peer_actors.iter().enumerate() {
                peer_actor
                    .send_message(NetworkActorMessage::new_command(
                        PublicNetworkCommand::ConnectPeer(
                            target_addr.clone(),
                            false,
                            PeerConnectSource::Manual,
                            None,
                        ),
                    ))
                    .map_err(|e| anyhow::anyhow!("connect peer {idx} failed: {e}"))?;
                tick_rt(&rt, Duration::from_millis(250));
            }
            tick_rt(&rt, Duration::from_millis(400));

            let connected_peers = rt.block_on(async {
                ractor::call!(target_actor, |reply| {
                    NetworkActorMessage::new_command(PublicNetworkCommand::ListPeers((), reply))
                })
                .map_err(|e| anyhow::anyhow!("ListPeers RPC failed: {e}"))?
                .map_err(|e| anyhow::anyhow!("ListPeers returned error: {e}"))
            })?;
            let connected_pks: Vec<Pubkey> = connected_peers.iter().map(|p| p.pubkey).collect();
            if connected_pks.len() != 2
                || !connected_pks.contains(&peer_pks[0])
                || !connected_pks.contains(&peer_pks[1])
            {
                failures.push(format!(
                    "NET-06 eviction order: expected oldest inbound peers [peer0={:?}, peer1={:?}] retained, got {:?}",
                    peer_pks[0], peer_pks[1], connected_pks
                ));
            }

            // For EVERY peer NOT currently in ListPeers (evicted), target's OpenChannel MUST fail
            // with "not connected" — if p2p_peers leaked, is_peer_connected stays true!
            for (idx, &evicted_pk) in peer_pks.iter().enumerate() {
                if connected_pks.contains(&evicted_pk) {
                    continue;
                }
                let open_res = rt.block_on(async {
                    ractor::call!(target_actor, |reply| {
                        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
                            OpenChannelCommand {
                                pubkey: evicted_pk,
                                public: false,
                                one_way: false,
                                shutdown_script: None,
                                funding_amount: FUNDING_AMOUNT,
                                funding_udt_type_script: None,
                                commitment_fee_rate: None,
                                commitment_delay_epoch: None,
                                funding_fee_rate: None,
                                tlc_expiry_delta: None,
                                tlc_min_value: None,
                                tlc_fee_proportional_millionths: None,
                                max_tlc_number_in_flight: None,
                                max_tlc_value_in_flight: None,
                            },
                            reply,
                        ))
                    })
                    .map_err(|e| anyhow::anyhow!("OpenChannel call failed: {e}"))
                })?;
                match open_res {
                    Err(err)
                        if err.contains("not connected") || err.contains("feature not found") => {}
                    other => {
                        failures.push(format!(
                            "NET-06 p2p_peers/features leak: evicted peer{idx} ({evicted_pk:?}) still appeared connected to target {target_pk:?}: {other:?}"
                        ));
                    }
                }
            }

            target_actor.stop(None);
            target_tracker.close();
            for (actor, tracker) in peer_actors.into_iter().zip(peer_trackers) {
                actor.stop(None);
                tracker.close();
            }
            tick_rt(&rt, Duration::from_millis(50));
            if failures.is_empty() {
                self.coverage.hit("dos_net06_inbound_eviction_no_leak");
            }
        }

        // =====================================================================
        // Probe 2 (NET-07): 5 Sybil peers flooding 20 unaccepted OpenChannelV2
        // offers each (100 total) must NOT exhaust the global pending limit or
        // block an honest peer from immediately opening a channel (NO TTL wait).
        // =====================================================================
        {
            let attackers = [0usize, 2, 3, 4, 5];
            let seed_edge =
                self.open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?;
            self.wait_online(0, 1, &seed_edge.channel)?;
            let pending_before_flood = self.runtime.nodes.borrow()[1].pending_channels.len();
            let seed_state = self
                .runtime
                .channel(0, &seed_edge.channel)
                .context("NET-07 missing seed channel state")?;
            let valid_nonce = seed_state
                .session
                .remote_nonce
                .clone()
                .or_else(|| seed_state.session.bootstrap_remote_nonce.clone())
                .context("NET-07 missing valid PubNonce")?;
            let shutdown_script = seed_state.get_local_shutdown_script();
            let reserved_ckb_amount = seed_state.local_reserved_ckb_amount;

            self.until(
                "NET-07 all 5 Sybil attackers and honest peer 6 connected to victim 1",
                |s| {
                    let connected = attackers
                        .into_iter()
                        .chain(std::iter::once(6usize))
                        .all(|peer| s.runtime.link(peer, 1));
                    Ok(connected.then_some(()))
                },
            )?;

            let chain_hash = get_chain_hash();
            let commitment_delay_epoch =
                EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1).full_value();
            let mut flood_handles = Vec::with_capacity(attackers.len());
            let mut sent_baselines = Vec::with_capacity(attackers.len());
            let synth_pk = |salt: u8, attacker: usize, idx: usize| -> Pubkey {
                let mut key = [0u8; 32];
                key[0] = salt;
                key[1] = (attacker as u8).wrapping_add(1);
                key[2] = (idx as u8).wrapping_add(1);
                Privkey::from(key).pubkey()
            };

            for &attacker in &attackers {
                let mut open_actions = Vec::with_capacity(OPEN_CHANNEL_PER_PEER_CAP);
                for i in 0..OPEN_CHANNEL_PER_PEER_CAP {
                    let mut cid_bytes = [0u8; 32];
                    cid_bytes[0] = 0xf7;
                    cid_bytes[1] = attacker as u8;
                    cid_bytes[2] = i as u8;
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
                        funding_pubkey: synth_pk(0x11, attacker, i),
                        tlc_basepoint: synth_pk(0x22, attacker, i),
                        first_per_commitment_point: synth_pk(0x33, attacker, i),
                        second_per_commitment_point: synth_pk(0x44, attacker, i),
                        channel_announcement_nonce: None,
                        initial_commitment_nonce: valid_nonce.clone(),
                        channel_flags: ChannelFlags::empty(),
                        channel_features: 1,
                    };
                    open_actions.push(InjectedWireAction::SendFrame(
                        FiberMessage::open_channel_v2(open_msg),
                    ));
                }
                let sent_before = self.runtime.links[&(attacker, 1)].injected_sent();
                let flood = Fault::FloodWire {
                    from: attacker,
                    to: 1,
                    actions: open_actions,
                    allow_malformed_disconnect: false,
                }
                .inject(&mut self.runtime)?;
                sent_baselines.push((attacker, sent_before));
                flood_handles.push(flood);
            }

            self.until(
                "NET-07 all 100 Sybil OpenChannelV2 frames delivered to victim 1",
                |s| {
                    let all_sent = sent_baselines.iter().all(|&(attacker, baseline)| {
                        s.runtime.links[&(attacker, 1)].injected_sent()
                            >= baseline + OPEN_CHANNEL_PER_PEER_CAP as u64
                    });
                    Ok(all_sent.then_some(()))
                },
            )?;
            for _ in 0..30 {
                self.step()?;
            }
            for flood in flood_handles {
                flood.heal(&mut self.runtime);
            }

            let pending_after_flood = self.runtime.nodes.borrow()[1]
                .pending_channels
                .len()
                .saturating_sub(pending_before_flood);
            if pending_after_flood > 50 {
                failures.push(format!(
                    "NET-07 unaccepted offer cap: expected victim pending_channels <= 50 (half of 100), got {pending_after_flood}"
                ));
            }

            // Do NOT advance clock — honest peer 6 MUST be able to open immediately!
            match self.open_between(6, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None) {
                Ok(honest_edge) => {
                    self.wait_online(6, 1, &honest_edge.channel)?;
                    self.coverage.hit("dos_net07_sybil_open_channel_isolation");
                }
                Err(err) => {
                    failures.push(format!(
                        "NET-07 honest open blocked: 5 Sybil peers (pending={pending_after_flood}) blocked honest peer 6 without TTL wait: {err}"
                    ));
                }
            }
        }

        // =====================================================================
        // Probe 3 (TM-03): 2^64 tlc_fee_proportional_millionths must be rejected
        // by verify_channel_update and never truncated to 0 by ChannelUpdateInfo::from.
        // =====================================================================
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build current_thread runtime for TM-03")?;
            let tmp = tempfile::tempdir().context("TM-03 tempdir")?;
            let store = open_store_with_migration(
                tmp.path(),
                true,
                0,
                Box::new(|_| true),
                Box::new(|_| {}),
            )
            .map_err(|e| anyhow::anyhow!("open store failed: {e}"))?;
            let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
            let chain_client = MockCkbChainClient::new(mock_chain_state.clone());

            let victim_pk = Privkey::from([0x61; 32]).pubkey();
            let relay_pk = Privkey::from([0x62; 32]).pubkey();
            let node1_key = Privkey::from([0x63; 32]);
            let node2_key = Privkey::from([0x64; 32]);
            let (n1_key, n2_key) = if node1_key.pubkey() < node2_key.pubkey() {
                (node1_key, node2_key)
            } else {
                (node2_key, node1_key)
            };

            let (_sup, _sup_h, _chain_actor, _chain_h, _svc, handle) = rt.block_on(async {
                let (sup, sup_h) = Actor::spawn(None, NoopSupervisor, ()).await?;
                let (chain_actor, chain_h) = Actor::spawn(
                    None,
                    MockChainActor::new(),
                    (None, mock_chain_state.clone()),
                )
                .await?;
                let cfg = GossipConfig::simulation(
                    victim_pk,
                    Duration::from_millis(200),
                    GossipPolicyConfig::default(),
                );
                let (svc, handle) = GossipService::start_simulated(
                    cfg,
                    store.clone(),
                    chain_actor.clone(),
                    chain_client.clone(),
                    None,
                    sup.get_cell(),
                    Arc::new(NoopGossipTransport),
                )
                .await;
                Ok::<_, anyhow::Error>((sup, sup_h, chain_actor, chain_h, svc, handle))
            })?;

            let chain_hash = get_chain_hash();
            let now_ms = self.clock_ms();
            let ckb_kp = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x65; 32])?;
            let pubkey_hash =
                &HashAlgorithm::CkbHash.hash(ckb_kp.x_only_public_key().0.serialize())[0..20];
            let funding_lock = get_script_by_contract(Contract::FundingLock, pubkey_hash);
            let funding_tx = TransactionBuilder::default()
                .output(
                    CellOutput::new_builder()
                        .capacity(2_000 * 100_000_000u64)
                        .lock(funding_lock)
                        .build(),
                )
                .output_data(Bytes::default())
                .build();
            let live_outpoint = OutPoint::new(funding_tx.hash(), 0);
            {
                let hash: Hash256 = funding_tx.hash().into();
                let mut st = mock_chain_state.write().unwrap();
                st.txs.insert(
                    hash,
                    fnn::ckb::client::GetTxResponse {
                        transaction: Some(funding_tx),
                        tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                            1,
                            Hash256::from([0xbb; 32]).into(),
                            0,
                        ),
                    },
                );
            }

            let mut ca = ChannelAnnouncement {
                node1_signature: None,
                node2_signature: None,
                ckb_signature: None,
                features: 0,
                chain_hash,
                channel_outpoint: live_outpoint.clone(),
                node1_id: n1_key.pubkey(),
                node2_id: n2_key.pubkey(),
                ckb_key: ckb_kp.x_only_public_key().0,
                capacity: 2_000 * 100_000_000u128,
                udt_type_script: None,
            };
            let ca_msg = ca.message_to_sign();
            ca.node1_signature = Some(n1_key.sign(ca_msg));
            ca.node2_signature = Some(n2_key.sign(ca_msg));
            ca.ckb_signature = Some(SchnorrSignature(
                SECP256K1.sign_schnorr_no_aux_rand(&ca_msg, &ckb_kp),
            ));

            handle
                .peer_connected(relay_pk, TentacleSessionId::from(1), false)
                .map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(10));
            handle
                .receive_message(
                    relay_pk,
                    GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                        messages: vec![BroadcastMessage::ChannelAnnouncement(ca)],
                    }),
                )
                .map_err(|e| anyhow::anyhow!(e))?;
            for _ in 0..10 {
                handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                tick_rt(&rt, Duration::from_millis(25));
            }
            ensure!(
                store
                    .get_latest_channel_announcement(&live_outpoint)
                    .is_some(),
                "TM-03 setup: live ChannelAnnouncement was not saved"
            );

            // Send validly signed ChannelUpdate with tlc_fee_proportional_millionths = 2^64.
            let mut overflow_cu = ChannelUpdate {
                signature: None,
                chain_hash,
                channel_outpoint: live_outpoint.clone(),
                timestamp: now_ms.saturating_add(1_000),
                message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                channel_flags: ChannelUpdateChannelFlags::empty(),
                tlc_expiry_delta: 40,
                tlc_minimum_value: 1_000,
                tlc_fee_proportional_millionths: 1u128 << 64,
            };
            overflow_cu.signature = Some(n1_key.sign(overflow_cu.message_to_sign()));

            let converted_info = ChannelUpdateInfo::from(&overflow_cu);
            if converted_info.fee_rate != u64::MAX {
                failures.push(format!(
                    "TM-03 truncation: ChannelUpdateInfo::from(2^64) yielded fee_rate={} (expected u64::MAX)",
                    converted_info.fee_rate
                ));
            }

            handle
                .receive_message(
                    relay_pk,
                    GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                        messages: vec![BroadcastMessage::ChannelUpdate(overflow_cu)],
                    }),
                )
                .map_err(|e| anyhow::anyhow!(e))?;
            for _ in 0..10 {
                handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                tick_rt(&rt, Duration::from_millis(25));
            }
            if let Some(saved) = store.get_latest_channel_update(&live_outpoint, true) {
                failures.push(format!(
                    "TM-03 gossip acceptance: ChannelUpdate with 2^64 fee rate was saved to store: fee={}",
                    saved.tlc_fee_proportional_millionths
                ));
            }

            // Control: valid ChannelUpdate with fee_rate = 1_000 from a fresh honest relay MUST be accepted.
            let honest_relay_pk = Privkey::from([0x66; 32]).pubkey();
            handle
                .peer_connected(honest_relay_pk, TentacleSessionId::from(2), false)
                .map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(10));
            let mut valid_cu = ChannelUpdate {
                signature: None,
                chain_hash,
                channel_outpoint: live_outpoint.clone(),
                timestamp: now_ms.saturating_add(2_000),
                message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                channel_flags: ChannelUpdateChannelFlags::empty(),
                tlc_expiry_delta: 40,
                tlc_minimum_value: 1_000,
                tlc_fee_proportional_millionths: 1_000,
            };
            valid_cu.signature = Some(n1_key.sign(valid_cu.message_to_sign()));
            handle
                .receive_message(
                    honest_relay_pk,
                    GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                        messages: vec![BroadcastMessage::ChannelUpdate(valid_cu)],
                    }),
                )
                .map_err(|e| anyhow::anyhow!(e))?;
            for _ in 0..10 {
                handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                tick_rt(&rt, Duration::from_millis(25));
            }
            if store
                .get_latest_channel_update(&live_outpoint, true)
                .map(|u| u.tlc_fee_proportional_millionths)
                != Some(1_000)
            {
                failures.push(
                    "TM-03 control: valid ChannelUpdate (fee_rate=1000) was not saved".to_owned(),
                );
            } else if failures.is_empty() {
                self.coverage.hit("dos_tm03_fee_rate_overflow_rejected");
            }
        }

        ensure!(
            failures.is_empty(),
            "network_types_security_regressions failed ({} issue(s)):\n- {}",
            failures.len(),
            failures.join("\n- ")
        );
        self.runtime
            .note("network_types_security_regressions (NET-06, NET-07, TM-03) passed");
        Ok(())
    }

    /// Deterministic DST regression for PR #1798 Issue #6 ("Drop stale gossip without penalizing
    /// the relaying peer"):
    /// - Honest passive broadcast of a legitimately signed `ChannelAnnouncement` whose valid
    ///   `FundingLock` output is already spent must be dropped without saving to store AND without
    ///   banning/disconnecting the honest relaying peer.
    /// - Honest active sync batch containing `[stale_spent_ca, live_ca]` must drop the stale
    ///   announcement without banning/disconnecting the syncing peer AND must still save the
    ///   subsequent live `ChannelAnnouncement` in the same batch (no sync stall/abort).
    /// - Control: forged spent-cell `ChannelAnnouncement`s (non-`FundingLock` script or mismatched
    ///   capacity) must still be rejected AND ban/disconnect the malicious sender.
    pub(super) fn gossip_stale_spent_announcement(&mut self) -> Result<()> {
        use ckb_types::core::{ScriptHashType, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint, Script};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::network::{
            NetworkActorMessage, PeerDisconnectReason, PublicNetworkCommand,
        };
        use fnn::fiber::types::{
            BroadcastMessage, BroadcastMessagesFilter, BroadcastMessagesFilterResult,
            ChannelAnnouncement, ChannelUpdate, ChannelUpdateChannelFlags,
            ChannelUpdateMessageFlags, Cursor, GetBroadcastMessagesResult,
        };
        use fnn::fiber::{Pubkey, SchnorrSignature};
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedGossipTransport, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use std::sync::{Arc, Mutex, RwLock};
        use std::time::Duration;

        struct NoopSupervisor;
        #[async_trait::async_trait]
        impl Actor for NoopSupervisor {
            type Msg = ();
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
        }

        struct RecordingGossipTransport {
            sent: Arc<Mutex<Vec<(TentacleSessionId, GossipMessage)>>>,
        }
        impl SimulatedGossipTransport for RecordingGossipTransport {
            fn send_gossip(
                &self,
                session_id: TentacleSessionId,
                message: GossipMessage,
            ) -> fnn::Result<()> {
                self.sent.lock().unwrap().push((session_id, message));
                Ok(())
            }
        }

        struct DisconnectCollector {
            disconnects: Arc<Mutex<Vec<(Pubkey, PeerDisconnectReason)>>>,
        }
        #[async_trait::async_trait]
        impl Actor for DisconnectCollector {
            type Msg = NetworkActorMessage;
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
            async fn handle(
                &self,
                _myself: ActorRef<Self::Msg>,
                message: Self::Msg,
                _state: &mut Self::State,
            ) -> std::result::Result<(), ActorProcessingErr> {
                if let NetworkActorMessage::PublicCommand(PublicNetworkCommand::DisconnectPeer(
                    peer,
                    reason,
                    reply,
                )) = message
                {
                    self.disconnects.lock().unwrap().push((peer, reason));
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                }
                Ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;
        let tick_rt = |rt: &tokio::runtime::Runtime, dur: Duration| {
            rt.block_on(async {
                tokio::task::yield_now().await;
                tokio::time::sleep(dur).await;
                tokio::task::yield_now().await;
            });
        };

        let gossip_dir = self.runtime.storage_root.join("gossip-stale-spent");
        std::fs::create_dir_all(&gossip_dir).context("create gossip-stale-spent dir")?;
        let _disk = crate::sqlite_vfs::SimulatedDisk::new_in_memory(&gossip_dir)
            .map_err(|e| anyhow::anyhow!(e))?;
        let store =
            open_store_with_migration(&gossip_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!("open_store_with_migration failed: {e}"))?;
        let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
        let chain_client = MockCkbChainClient::new(mock_chain_state.clone());
        let disconnects = Arc::new(Mutex::new(Vec::new()));
        let sent_messages = Arc::new(Mutex::new(Vec::new()));

        let victim_pk = Privkey::from([0x11; 32]).pubkey();
        let honest_active_pk = Privkey::from([0x21; 32]).pubkey();
        let honest_passive_pk = Privkey::from([0x22; 32]).pubkey();
        let forged_lock_attacker_pk = Privkey::from([0x23; 32]).pubkey();
        let forged_cap_attacker_pk = Privkey::from([0x24; 32]).pubkey();

        let (_sup, _sup_h, _probe, _probe_h, _chain_actor, _chain_h, _svc, handle) =
            rt.block_on(async {
                let (sup, sup_h) = Actor::spawn(None, NoopSupervisor, ()).await?;
                let (probe, probe_h) = Actor::spawn(
                    None,
                    DisconnectCollector {
                        disconnects: disconnects.clone(),
                    },
                    (),
                )
                .await?;
                let (chain_actor, chain_h) = Actor::spawn(
                    None,
                    MockChainActor::new(),
                    (None, mock_chain_state.clone()),
                )
                .await?;
                let cfg = GossipConfig::simulation(
                    victim_pk,
                    Duration::from_millis(200),
                    GossipPolicyConfig::default(),
                );
                let (svc, handle) = GossipService::start_simulated(
                    cfg,
                    store.clone(),
                    chain_actor.clone(),
                    chain_client.clone(),
                    Some(probe.clone()),
                    sup.get_cell(),
                    Arc::new(RecordingGossipTransport {
                        sent: sent_messages.clone(),
                    }),
                )
                .await;
                Ok::<_, anyhow::Error>((
                    sup,
                    sup_h,
                    probe,
                    probe_h,
                    chain_actor,
                    chain_h,
                    svc,
                    handle,
                ))
            })?;

        let chain_hash = get_chain_hash();
        let ch_node1_key = Privkey::from([0x61; 32]);
        let ch_node2_key = Privkey::from([0x62; 32]);

        let make_signed_ca = |outpoint: OutPoint, ckb_kp: &secp256k1::Keypair, capacity: u128| {
            let mut ca = ChannelAnnouncement {
                node1_signature: None,
                node2_signature: None,
                ckb_signature: None,
                features: 0,
                chain_hash,
                channel_outpoint: outpoint,
                node1_id: ch_node1_key.pubkey(),
                node2_id: ch_node2_key.pubkey(),
                ckb_key: ckb_kp.x_only_public_key().0,
                capacity,
                udt_type_script: None,
            };
            let msg = ca.message_to_sign();
            ca.node1_signature = Some(ch_node1_key.sign(msg));
            ca.node2_signature = Some(ch_node2_key.sign(msg));
            ca.ckb_signature = Some(SchnorrSignature(
                SECP256K1.sign_schnorr_no_aux_rand(&msg, ckb_kp),
            ));
            ca
        };

        let commit_mock_tx = |tx: ckb_types::core::TransactionView| {
            let hash: Hash256 = tx.hash().into();
            let mut st = mock_chain_state.write().unwrap();
            let block_num = st.txs.len() as u64 + 1;
            st.txs.insert(
                hash,
                fnn::ckb::client::GetTxResponse {
                    transaction: Some(tx),
                    tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                        block_num,
                        Hash256::from([0xbb; 32]).into(),
                        0,
                    ),
                },
            );
        };

        let spend_outpoint = |outpoint: &OutPoint, salt: u8| {
            let spend_tx = TransactionBuilder::default()
                .input(CellInput::new(outpoint.clone(), 0))
                .output(
                    CellOutput::new_builder()
                        .capacity(1_999 * 100_000_000u64)
                        .lock(
                            Script::new_builder()
                                .code_hash(Hash256::from([salt; 32]))
                                .hash_type(ScriptHashType::Type)
                                .build(),
                        )
                        .build(),
                )
                .output_data(Bytes::default())
                .build();
            commit_mock_tx(spend_tx);
        };

        // Connect honest active-sync peer first and let GossipActor start active sync with it
        // before connecting the passive/attacker peers so active sync peer selection is
        // 100% deterministic.
        let active_session = TentacleSessionId::from(101);
        handle
            .peer_connected(honest_active_pk, active_session, true)
            .map_err(|e| anyhow::anyhow!(e))?;

        let mut active_req_id = None;
        for _ in 0..60 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(25));
            let sent = sent_messages.lock().unwrap();
            if let Some(id) = sent.iter().find_map(|(sid, msg)| {
                if *sid == active_session {
                    if let GossipMessage::GetBroadcastMessages(req) = msg {
                        return Some(req.id);
                    }
                }
                None
            }) {
                active_req_id = Some(id);
                break;
            }
        }
        let active_req_id = active_req_id
            .context("GossipActor did not issue GetBroadcastMessages for active sync peer")?;

        handle
            .peer_connected(honest_passive_pk, TentacleSessionId::from(102), false)
            .map_err(|e| anyhow::anyhow!(e))?;
        handle
            .peer_connected(forged_lock_attacker_pk, TentacleSessionId::from(103), false)
            .map_err(|e| anyhow::anyhow!(e))?;
        handle
            .peer_connected(forged_cap_attacker_pk, TentacleSessionId::from(104), false)
            .map_err(|e| anyhow::anyhow!(e))?;

        let mut failures: Vec<String> = Vec::new();

        // =====================================================================
        // Case 1a: Honest stale spent ChannelAnnouncement via passive broadcast
        // =====================================================================
        let ckb_kp_passive = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x81; 32])?;
        let passive_pkh =
            &HashAlgorithm::CkbHash.hash(ckb_kp_passive.x_only_public_key().0.serialize())[0..20];
        let passive_funding_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(2_000 * 100_000_000u64)
                    .lock(get_script_by_contract(Contract::FundingLock, passive_pkh))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let stale_passive_outpoint = OutPoint::new(passive_funding_tx.hash(), 0);
        commit_mock_tx(passive_funding_tx);
        spend_outpoint(&stale_passive_outpoint, 0x51);

        let stale_passive_ca = make_signed_ca(
            stale_passive_outpoint.clone(),
            &ckb_kp_passive,
            1_000 * 100_000_000,
        );
        handle
            .receive_message(
                honest_passive_pk,
                GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                    messages: vec![BroadcastMessage::ChannelAnnouncement(stale_passive_ca)],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..20 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }

        if store
            .get_latest_channel_announcement(&stale_passive_outpoint)
            .is_some()
        {
            failures.push(
                "passive stale spent ChannelAnnouncement was saved to store instead of dropped"
                    .to_owned(),
            );
        }
        {
            let recorded = disconnects.lock().unwrap();
            if recorded.iter().any(|(pk, _)| *pk == honest_passive_pk) {
                failures.push(format!(
                    "honest passive relaying peer was wrongfully banned/disconnected for stale spent ChannelAnnouncement: {recorded:?}"
                ));
            }
        }

        // =====================================================================
        // Case 1b: Honest stale spent ChannelAnnouncement + trailing live CA
        //          in the SAME active sync batch (GetBroadcastMessagesResult)
        // =====================================================================
        let ckb_kp_active_stale = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x82; 32])?;
        let active_stale_pkh = &HashAlgorithm::CkbHash
            .hash(ckb_kp_active_stale.x_only_public_key().0.serialize())[0..20];
        let active_stale_funding_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(2_000 * 100_000_000u64)
                    .lock(get_script_by_contract(
                        Contract::FundingLock,
                        active_stale_pkh,
                    ))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let stale_active_outpoint = OutPoint::new(active_stale_funding_tx.hash(), 0);
        commit_mock_tx(active_stale_funding_tx);
        spend_outpoint(&stale_active_outpoint, 0x52);

        let ckb_kp_active_live_before =
            secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x86; 32])?;
        let active_live_before_pkh = &HashAlgorithm::CkbHash
            .hash(ckb_kp_active_live_before.x_only_public_key().0.serialize())[0..20];
        let active_live_before_funding_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(2_000 * 100_000_000u64)
                    .lock(get_script_by_contract(
                        Contract::FundingLock,
                        active_live_before_pkh,
                    ))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let live_active_before_outpoint = OutPoint::new(active_live_before_funding_tx.hash(), 0);
        commit_mock_tx(active_live_before_funding_tx);

        let ckb_kp_active_live = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x83; 32])?;
        let active_live_pkh = &HashAlgorithm::CkbHash
            .hash(ckb_kp_active_live.x_only_public_key().0.serialize())[0..20];
        let active_live_funding_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(2_000 * 100_000_000u64)
                    .lock(get_script_by_contract(
                        Contract::FundingLock,
                        active_live_pkh,
                    ))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let live_active_outpoint = OutPoint::new(active_live_funding_tx.hash(), 0);
        commit_mock_tx(active_live_funding_tx);

        let live_active_before_ca = make_signed_ca(
            live_active_before_outpoint.clone(),
            &ckb_kp_active_live_before,
            1_000 * 100_000_000,
        );
        let stale_active_ca = make_signed_ca(
            stale_active_outpoint.clone(),
            &ckb_kp_active_stale,
            1_000 * 100_000_000,
        );
        let live_active_ca = make_signed_ca(
            live_active_outpoint.clone(),
            &ckb_kp_active_live,
            1_000 * 100_000_000,
        );
        // Trailing ChannelUpdate for the verified spent channel (#12): active sync must advance
        // its cursor past this update without stalling or banning the honest relaying peer.
        let mut stale_active_cu = ChannelUpdate {
            signature: None,
            chain_hash,
            channel_outpoint: stale_active_outpoint.clone(),
            timestamp: self.clock_ms() + 1_000,
            message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
            channel_flags: ChannelUpdateChannelFlags::empty(),
            tlc_expiry_delta: 60 * 60 * 1000,
            tlc_minimum_value: 1_000,
            tlc_fee_proportional_millionths: 1_000,
        };
        stale_active_cu.signature = Some(ch_node1_key.sign(stale_active_cu.message_to_sign()));

        handle
            .receive_message(
                honest_active_pk,
                GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
                    id: active_req_id,
                    messages: vec![
                        BroadcastMessage::ChannelAnnouncement(live_active_before_ca),
                        BroadcastMessage::ChannelAnnouncement(stale_active_ca),
                        BroadcastMessage::ChannelUpdate(stale_active_cu.clone()),
                        BroadcastMessage::ChannelAnnouncement(live_active_ca),
                    ],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..20 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }

        // Also send a batch whose LAST message is a ChannelUpdate for the verified spent channel
        // (#12) to verify the active-sync cursor advances past it and issues a follow-up request.
        let followup_req_id = {
            let sent = sent_messages.lock().unwrap();
            sent.iter().rev().find_map(|(sid, msg)| {
                if *sid == active_session {
                    if let GossipMessage::GetBroadcastMessages(req) = msg {
                        if req.id != active_req_id {
                            return Some(req.id);
                        }
                    }
                }
                None
            })
        };
        if let Some(req2_id) = followup_req_id {
            let mut trailing_spent_cu = ChannelUpdate {
                signature: None,
                chain_hash,
                channel_outpoint: stale_active_outpoint.clone(),
                timestamp: self.clock_ms() + 2_000,
                message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                channel_flags: ChannelUpdateChannelFlags::empty(),
                tlc_expiry_delta: 60 * 60 * 1000,
                tlc_minimum_value: 1_000,
                tlc_fee_proportional_millionths: 1_000,
            };
            trailing_spent_cu.signature =
                Some(ch_node1_key.sign(trailing_spent_cu.message_to_sign()));
            let trailing_cursor =
                BroadcastMessageWithTimestamp::ChannelUpdate(trailing_spent_cu.clone()).cursor();
            handle
                .receive_message(
                    honest_active_pk,
                    GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
                        id: req2_id,
                        messages: vec![BroadcastMessage::ChannelUpdate(trailing_spent_cu)],
                    }),
                )
                .map_err(|e| anyhow::anyhow!(e))?;
            for _ in 0..20 {
                handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                tick_rt(&rt, Duration::from_millis(50));
            }
            let advanced_past_cu = {
                let sent = sent_messages.lock().unwrap();
                sent.iter().any(|(sid, msg)| {
                    *sid == active_session
                        && matches!(
                            msg,
                            GossipMessage::GetBroadcastMessages(req)
                                if req.id != active_req_id
                                    && req.id != req2_id
                                    && req.after_cursor >= trailing_cursor
                        )
                })
            };
            if !advanced_past_cu {
                failures.push(
                    "PR #1798 #12: active-sync cursor stalled on trailing ChannelUpdate for verified spent channel"
                        .to_owned(),
                );
            } else {
                self.coverage
                    .hit("gossip_stale_spent_trailing_channel_update");
            }
        }

        // =====================================================================
        // Case 1c (#14): BroadcastMessagesFilter(Cursor::max()) unsubscribe stops
        //          pushing new gossip AND allows peer to resubscribe cleanly.
        // =====================================================================
        let passive_session = TentacleSessionId::from(102);
        let make_signed_na = |key_byte: u8, ts: u64| -> NodeAnnouncement {
            let k = Privkey::from([key_byte; 32]);
            NodeAnnouncement::new_signed(
                AnnouncedNodeName::from_string(&format!("na-{key_byte}")).unwrap(),
                FeatureVector::default(),
                vec![],
                &k,
                chain_hash,
                ts,
                0,
                UdtCfgInfos::default(),
                "0.1.0".to_string(),
            )
        };
        handle
            .receive_message(
                honest_passive_pk,
                GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                    chain_hash,
                    after_cursor: Cursor::default(),
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..8 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(25));
        }
        let na1 = make_signed_na(0x91, self.clock_ms() + 10_000);
        store.save_node_announcement(na1.clone());
        for _ in 0..10 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }
        let pushed_before_unsub = sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(sid, msg)| {
                *sid == passive_session
                    && matches!(msg, GossipMessage::BroadcastMessagesFilterResult(_))
            })
            .count();
        if pushed_before_unsub == 0 {
            failures.push(
                "PR #1798 #14: subscribed peer did not receive initial gossip before unsubscribe"
                    .to_owned(),
            );
        }
        // Unsubscribe with Cursor::max() -> old filter actor must stop pushing new gossip.
        handle
            .receive_message(
                honest_passive_pk,
                GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                    chain_hash,
                    after_cursor: Cursor::max(),
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..10 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(25));
        }
        let count_at_unsub = sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(sid, msg)| {
                *sid == passive_session
                    && matches!(msg, GossipMessage::BroadcastMessagesFilterResult(_))
            })
            .count();
        let na2 = make_signed_na(0x92, self.clock_ms() + 20_000);
        store.save_node_announcement(na2);
        for _ in 0..12 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }
        let count_after_unsub = sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(sid, msg)| {
                *sid == passive_session
                    && matches!(msg, GossipMessage::BroadcastMessagesFilterResult(_))
            })
            .count();
        if count_after_unsub > count_at_unsub {
            failures.push(
                "PR #1798 #14: unsubscribed peer (Cursor::max()) still received pushed gossip from old filter actor"
                    .to_owned(),
            );
        }
        // Resubscribe with Cursor::default() -> peer must receive new gossip again!
        handle
            .receive_message(
                honest_passive_pk,
                GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                    chain_hash,
                    after_cursor: Cursor::default(),
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..8 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(25));
        }
        let na3 = make_signed_na(0x93, self.clock_ms() + 30_000);
        store.save_node_announcement(na3);
        for _ in 0..12 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }
        let count_after_resub = sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(sid, msg)| {
                *sid == passive_session
                    && matches!(msg, GossipMessage::BroadcastMessagesFilterResult(_))
            })
            .count();
        if count_after_resub <= count_after_unsub {
            failures.push(
                "PR #1798 #14: peer failed to receive gossip after resubscribing following Cursor::max() unsubscribe"
                    .to_owned(),
            );
        } else {
            self.coverage.hit("gossip_filter_unsubscribe_resubscribe");
        }

        if store
            .get_latest_channel_announcement(&stale_active_outpoint)
            .is_some()
        {
            failures.push(
                "active-sync stale spent ChannelAnnouncement was saved to store instead of dropped"
                    .to_owned(),
            );
        }
        {
            let recorded = disconnects.lock().unwrap();
            if recorded.iter().any(|(pk, _)| *pk == honest_active_pk) {
                failures.push(format!(
                    "honest active-sync peer was wrongfully banned/disconnected for stale spent ChannelAnnouncement: {recorded:?}"
                ));
            }
        }
        if store
            .get_latest_channel_announcement(&live_active_before_outpoint)
            .is_none()
            || store
                .get_latest_channel_announcement(&live_active_outpoint)
                .is_none()
        {
            failures.push(
                "active-sync batch stalled/aborted on stale spent ChannelAnnouncement and failed to save sibling live ChannelAnnouncement(s)"
                    .to_owned(),
            );
        }
        {
            let sent = sent_messages.lock().unwrap();
            let issued_followup_get = sent.iter().any(|(sid, msg)| {
                *sid == active_session
                    && matches!(msg, GossipMessage::GetBroadcastMessages(req) if req.id != active_req_id)
            });
            if !issued_followup_get {
                failures.push(
                    "active-sync session aborted/stalled after stale spent ChannelAnnouncement instead of continuing to next GetBroadcastMessages request"
                        .to_owned(),
                );
            }
        }

        // =====================================================================
        // Case 2: Control — forged spent ChannelAnnouncements MUST still ban
        //         the malicious sender (non-FundingLock script & capacity mismatch)
        // =====================================================================
        let ckb_kp_forged_lock = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x84; 32])?;
        let forged_lock_pkh = &HashAlgorithm::CkbHash
            .hash(ckb_kp_forged_lock.x_only_public_key().0.serialize())[0..20];
        let wrong_lock = Script::new_builder()
            .code_hash(Hash256::from([0x99; 32]))
            .hash_type(ScriptHashType::Type)
            .args(forged_lock_pkh.pack())
            .build();
        let forged_lock_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(2_000 * 100_000_000u64)
                    .lock(wrong_lock)
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let forged_lock_outpoint = OutPoint::new(forged_lock_tx.hash(), 0);
        commit_mock_tx(forged_lock_tx);
        spend_outpoint(&forged_lock_outpoint, 0x53);

        let forged_lock_ca = make_signed_ca(
            forged_lock_outpoint.clone(),
            &ckb_kp_forged_lock,
            1_000 * 100_000_000,
        );
        handle
            .receive_message(
                forged_lock_attacker_pk,
                GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                    messages: vec![BroadcastMessage::ChannelAnnouncement(forged_lock_ca)],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;

        let ckb_kp_forged_cap = secp256k1::Keypair::from_seckey_slice(SECP256K1, &[0x85; 32])?;
        let forged_cap_pkh = &HashAlgorithm::CkbHash
            .hash(ckb_kp_forged_cap.x_only_public_key().0.serialize())[0..20];
        let forged_cap_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(1_000 * 100_000_000u64)
                    .lock(get_script_by_contract(
                        Contract::FundingLock,
                        forged_cap_pkh,
                    ))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let forged_cap_outpoint = OutPoint::new(forged_cap_tx.hash(), 0);
        commit_mock_tx(forged_cap_tx);
        spend_outpoint(&forged_cap_outpoint, 0x54);

        let forged_cap_ca = make_signed_ca(
            forged_cap_outpoint.clone(),
            &ckb_kp_forged_cap,
            5_000 * 100_000_000,
        );
        handle
            .receive_message(
                forged_cap_attacker_pk,
                GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                    messages: vec![BroadcastMessage::ChannelAnnouncement(forged_cap_ca)],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;

        for _ in 0..20 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }

        if store
            .get_latest_channel_announcement(&forged_lock_outpoint)
            .is_some()
        {
            failures.push("control: forged non-FundingLock spent CA was saved to store".to_owned());
        }
        if store
            .get_latest_channel_announcement(&forged_cap_outpoint)
            .is_some()
        {
            failures
                .push("control: forged capacity-mismatched spent CA was saved to store".to_owned());
        }
        {
            let recorded = disconnects.lock().unwrap();
            if !recorded.iter().any(|(pk, reason)| {
                *pk == forged_lock_attacker_pk && matches!(reason, PeerDisconnectReason::Banned)
            }) {
                failures.push(format!(
                    "control: forged non-FundingLock spent CA sender was NOT banned: {recorded:?}"
                ));
            }
            if !recorded.iter().any(|(pk, reason)| {
                *pk == forged_cap_attacker_pk && matches!(reason, PeerDisconnectReason::Banned)
            }) {
                failures.push(format!(
                    "control: forged capacity-mismatched spent CA sender was NOT banned: {recorded:?}"
                ));
            }
        }

        ensure!(
            failures.is_empty(),
            "gossip_stale_spent_announcement failed ({} issue(s)):\n- {}",
            failures.len(),
            failures.join("\n- ")
        );
        self.coverage.hit("gossip_stale_spent_announcement_no_ban");
        self.coverage.hit("gossip_forged_spent_announcement_banned");
        self.runtime
            .note("gossip_stale_spent_announcement (PR #1798 Issue #6) passed");
        Ok(())
    }

    /// Seeded Swarm chaos probe for PR #1798 Issue #6: replays legitimately signed spent
    /// `FundingLock` `ChannelAnnouncement`s from honest peers (both passive broadcast and active
    /// sync batch with a trailing live announcement) and asserts zero false-positive bans, stale
    /// channels excluded from store, and trailing live channels saved.
    pub(super) fn run_seeded_gossip_stale_spent_chaos_probe(&mut self, seed: u64) -> Result<()> {
        use ckb_types::core::{ScriptHashType, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint, Script};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::network::{
            NetworkActorMessage, PeerDisconnectReason, PublicNetworkCommand,
        };
        use fnn::fiber::types::{
            BroadcastMessage, BroadcastMessagesFilter, BroadcastMessagesFilterResult,
            ChannelAnnouncement, ChannelUpdate, ChannelUpdateChannelFlags,
            ChannelUpdateMessageFlags, Cursor, GetBroadcastMessagesResult,
        };
        use fnn::fiber::{Pubkey, SchnorrSignature};
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedGossipTransport, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use rand::{rngs::StdRng, Rng, SeedableRng};
        use std::sync::{Arc, Mutex, RwLock};
        use std::time::Duration;

        struct NoopSup;
        #[async_trait::async_trait]
        impl Actor for NoopSup {
            type Msg = ();
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
        }

        struct RecordingTransport(Arc<Mutex<Vec<(TentacleSessionId, GossipMessage)>>>);
        impl SimulatedGossipTransport for RecordingTransport {
            fn send_gossip(
                &self,
                session_id: TentacleSessionId,
                message: GossipMessage,
            ) -> fnn::Result<()> {
                self.0.lock().unwrap().push((session_id, message));
                Ok(())
            }
        }

        struct BanCollector(Arc<Mutex<Vec<(Pubkey, PeerDisconnectReason)>>>);
        #[async_trait::async_trait]
        impl Actor for BanCollector {
            type Msg = NetworkActorMessage;
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
            async fn handle(
                &self,
                _myself: ActorRef<Self::Msg>,
                message: Self::Msg,
                _state: &mut Self::State,
            ) -> std::result::Result<(), ActorProcessingErr> {
                if let NetworkActorMessage::PublicCommand(PublicNetworkCommand::DisconnectPeer(
                    peer,
                    reason,
                    reply,
                )) = message
                {
                    self.0.lock().unwrap().push((peer, reason));
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                }
                Ok(())
            }
        }

        let mut rng = StdRng::seed_from_u64(seed ^ 0x676f_7373_6970_3636);
        let rand_privkey = |rng: &mut StdRng| -> Privkey {
            let mut b = [0u8; 32];
            rng.fill(&mut b);
            b[0] |= 1;
            Privkey::from(b)
        };
        let rand_ckb_kp = |rng: &mut StdRng| -> Result<secp256k1::Keypair> {
            let mut b = [0u8; 32];
            rng.fill(&mut b);
            b[0] |= 1;
            Ok(secp256k1::Keypair::from_seckey_slice(SECP256K1, &b)?)
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;
        let tick_rt = |rt: &tokio::runtime::Runtime, dur: Duration| {
            rt.block_on(async {
                tokio::task::yield_now().await;
                tokio::time::sleep(dur).await;
                tokio::task::yield_now().await;
            });
        };

        let dir = self
            .runtime
            .storage_root
            .join(format!("swarm-gossip-stale-{seed}"));
        std::fs::create_dir_all(&dir)?;
        let _disk =
            crate::sqlite_vfs::SimulatedDisk::new_in_memory(&dir).map_err(|e| anyhow::anyhow!(e))?;
        let store = open_store_with_migration(&dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
            .map_err(|e| anyhow::anyhow!(e))?;

        let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
        let chain_client = MockCkbChainClient::new(mock_chain_state.clone());
        let disconnects = Arc::new(Mutex::new(Vec::new()));
        let sent_messages = Arc::new(Mutex::new(Vec::new()));

        let victim_pk = rand_privkey(&mut rng).pubkey();
        let honest_active_pk = rand_privkey(&mut rng).pubkey();
        let honest_passive_pk = rand_privkey(&mut rng).pubkey();
        let n1 = rand_privkey(&mut rng);
        let n2 = rand_privkey(&mut rng);

        let (_sup, _sup_h, _probe, _probe_h, _chain_actor, _chain_h, _svc, handle) =
            rt.block_on(async {
                let (sup, sup_h) = Actor::spawn(None, NoopSup, ()).await?;
                let (probe, probe_h) =
                    Actor::spawn(None, BanCollector(disconnects.clone()), ()).await?;
                let (chain_actor, chain_h) = Actor::spawn(
                    None,
                    MockChainActor::new(),
                    (None, mock_chain_state.clone()),
                )
                .await?;
                let cfg = GossipConfig::simulation(
                    victim_pk,
                    Duration::from_millis(200),
                    GossipPolicyConfig::default(),
                );
                let (svc, handle) = GossipService::start_simulated(
                    cfg,
                    store.clone(),
                    chain_actor.clone(),
                    chain_client.clone(),
                    Some(probe.clone()),
                    sup.get_cell(),
                    Arc::new(RecordingTransport(sent_messages.clone())),
                )
                .await;
                Ok::<_, anyhow::Error>((
                    sup,
                    sup_h,
                    probe,
                    probe_h,
                    chain_actor,
                    chain_h,
                    svc,
                    handle,
                ))
            })?;

        let chain_hash = get_chain_hash();
        let active_session = TentacleSessionId::from(201);
        handle
            .peer_connected(honest_active_pk, active_session, true)
            .map_err(|e| anyhow::anyhow!(e))?;
        handle
            .peer_connected(honest_passive_pk, TentacleSessionId::from(202), false)
            .map_err(|e| anyhow::anyhow!(e))?;

        let mut active_req_id = None;
        for _ in 0..60 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(25));
            let sent = sent_messages.lock().unwrap();
            if let Some(id) = sent.iter().find_map(|(sid, msg)| {
                if *sid == active_session {
                    if let GossipMessage::GetBroadcastMessages(req) = msg {
                        return Some(req.id);
                    }
                }
                None
            }) {
                active_req_id = Some(id);
                break;
            }
        }
        let active_req_id =
            active_req_id.context("swarm stale gossip probe: missing GetBroadcastMessages")?;

        let commit_tx = |tx: ckb_types::core::TransactionView| {
            let hash: Hash256 = tx.hash().into();
            let mut st = mock_chain_state.write().unwrap();
            let block_num = st.txs.len() as u64 + 1;
            st.txs.insert(
                hash,
                fnn::ckb::client::GetTxResponse {
                    transaction: Some(tx),
                    tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                        block_num,
                        Hash256::from([0xbd; 32]).into(),
                        0,
                    ),
                },
            );
        };

        let build_funding_and_ca =
            |ckb_kp: &secp256k1::Keypair, onchain_ckb: u64, announced_ckb: u64, spend: bool| {
                let pkh =
                    &HashAlgorithm::CkbHash.hash(ckb_kp.x_only_public_key().0.serialize())[0..20];
                let funding_tx = TransactionBuilder::default()
                    .output(
                        CellOutput::new_builder()
                            .capacity(onchain_ckb * 100_000_000u64)
                            .lock(get_script_by_contract(Contract::FundingLock, pkh))
                            .build(),
                    )
                    .output_data(Bytes::default())
                    .build();
                let outpoint = OutPoint::new(funding_tx.hash(), 0);
                commit_tx(funding_tx);
                if spend {
                    let spend_tx = TransactionBuilder::default()
                        .input(CellInput::new(outpoint.clone(), 0))
                        .output(
                            CellOutput::new_builder()
                                .capacity((onchain_ckb - 1) * 100_000_000u64)
                                .lock(
                                    Script::new_builder()
                                        .code_hash(Hash256::from([0x7a; 32]))
                                        .hash_type(ScriptHashType::Type)
                                        .build(),
                                )
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    commit_tx(spend_tx);
                }
                let mut ca = ChannelAnnouncement {
                    node1_signature: None,
                    node2_signature: None,
                    ckb_signature: None,
                    features: 0,
                    chain_hash,
                    channel_outpoint: outpoint.clone(),
                    node1_id: n1.pubkey(),
                    node2_id: n2.pubkey(),
                    ckb_key: ckb_kp.x_only_public_key().0,
                    capacity: u128::from(announced_ckb) * 100_000_000u128,
                    udt_type_script: None,
                };
                let msg = ca.message_to_sign();
                ca.node1_signature = Some(n1.sign(msg));
                ca.node2_signature = Some(n2.sign(msg));
                ca.ckb_signature = Some(SchnorrSignature(
                    SECP256K1.sign_schnorr_no_aux_rand(&msg, ckb_kp),
                ));
                (outpoint, ca)
            };

        let cap_passive = rng.random_range(1_500..=4_000u64);
        let cap_active = rng.random_range(1_500..=4_000u64);
        let ckb_passive = rand_ckb_kp(&mut rng)?;
        let ckb_active_stale = rand_ckb_kp(&mut rng)?;
        let ckb_active_live = rand_ckb_kp(&mut rng)?;

        let (stale_passive_op, stale_passive_ca) =
            build_funding_and_ca(&ckb_passive, cap_passive, cap_passive - 200, true);
        let (stale_active_op, stale_active_ca) =
            build_funding_and_ca(&ckb_active_stale, cap_active, cap_active - 200, true);
        let (live_active_op, live_active_ca) =
            build_funding_and_ca(&ckb_active_live, cap_active, cap_active - 200, false);

        let mut stale_active_cu = ChannelUpdate {
            signature: None,
            chain_hash,
            channel_outpoint: stale_active_op.clone(),
            timestamp: self.clock_ms() + 1_000,
            message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
            channel_flags: ChannelUpdateChannelFlags::empty(),
            tlc_expiry_delta: 60 * 60 * 1000,
            tlc_minimum_value: 1_000,
            tlc_fee_proportional_millionths: 1_000,
        };
        stale_active_cu.signature = Some(n1.sign(stale_active_cu.message_to_sign()));
        let trailing_cu_cursor =
            BroadcastMessageWithTimestamp::ChannelUpdate(stale_active_cu.clone()).cursor();

        handle
            .receive_message(
                honest_passive_pk,
                GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                    messages: vec![BroadcastMessage::ChannelAnnouncement(stale_passive_ca)],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        handle
            .receive_message(
                honest_active_pk,
                GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
                    id: active_req_id,
                    messages: vec![
                        BroadcastMessage::ChannelAnnouncement(stale_active_ca),
                        BroadcastMessage::ChannelAnnouncement(live_active_ca),
                        BroadcastMessage::ChannelUpdate(stale_active_cu),
                    ],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;

        for _ in 0..20 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }

        ensure!(
            store
                .get_latest_channel_announcement(&stale_passive_op)
                .is_none(),
            "swarm stale gossip probe: passive stale spent CA was saved to store"
        );
        ensure!(
            store
                .get_latest_channel_announcement(&stale_active_op)
                .is_none(),
            "swarm stale gossip probe: active-sync stale spent CA was saved to store"
        );
        ensure!(
            store
                .get_latest_channel_announcement(&live_active_op)
                .is_some(),
            "swarm stale gossip probe: trailing live CA in active-sync batch was not saved"
        );
        {
            let sent = sent_messages.lock().unwrap();
            let advanced = sent.iter().any(|(sid, msg)| {
                *sid == active_session
                    && matches!(
                        msg,
                        GossipMessage::GetBroadcastMessages(req)
                            if req.id != active_req_id && req.after_cursor >= trailing_cu_cursor
                    )
            });
            ensure!(
                advanced,
                "swarm stale gossip probe (#12): active sync did not advance cursor past trailing ChannelUpdate for spent channel"
            );
        }
        self.coverage
            .hit("gossip_stale_spent_trailing_channel_update");

        // Swarm #14: BroadcastMessagesFilter(Cursor::max()) unsubscribe + resubscribe probe.
        let passive_session = TentacleSessionId::from(202);
        let na_a = NodeAnnouncement::new_signed(
            AnnouncedNodeName::from_string("swarm-na-a").unwrap(),
            FeatureVector::default(),
            vec![],
            &n1,
            chain_hash,
            self.clock_ms() + 10_000,
            0,
            UdtCfgInfos::default(),
            "0.1.0".to_string(),
        );
        handle
            .receive_message(
                honest_passive_pk,
                GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                    chain_hash,
                    after_cursor: Cursor::default(),
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..8 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(25));
        }
        store.save_node_announcement(na_a);
        for _ in 0..10 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }
        handle
            .receive_message(
                honest_passive_pk,
                GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                    chain_hash,
                    after_cursor: Cursor::max(),
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..10 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(25));
        }
        let pushed_at_unsub = sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(sid, msg)| {
                *sid == passive_session
                    && matches!(msg, GossipMessage::BroadcastMessagesFilterResult(_))
            })
            .count();
        let na_b = NodeAnnouncement::new_signed(
            AnnouncedNodeName::from_string("swarm-na-b").unwrap(),
            FeatureVector::default(),
            vec![],
            &n2,
            chain_hash,
            self.clock_ms() + 20_000,
            0,
            UdtCfgInfos::default(),
            "0.1.0".to_string(),
        );
        store.save_node_announcement(na_b);
        for _ in 0..10 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }
        let pushed_after_unsub = sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(sid, msg)| {
                *sid == passive_session
                    && matches!(msg, GossipMessage::BroadcastMessagesFilterResult(_))
            })
            .count();
        ensure!(
            pushed_after_unsub == pushed_at_unsub,
            "swarm gossip probe (#14): unsubscribed peer still received gossip pushes"
        );
        handle
            .receive_message(
                honest_passive_pk,
                GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                    chain_hash,
                    after_cursor: Cursor::default(),
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..8 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(25));
        }
        let na_c = NodeAnnouncement::new_signed(
            AnnouncedNodeName::from_string("swarm-na-c").unwrap(),
            FeatureVector::default(),
            vec![],
            &n1,
            chain_hash,
            self.clock_ms() + 30_000,
            0,
            UdtCfgInfos::default(),
            "0.1.0".to_string(),
        );
        store.save_node_announcement(na_c);
        for _ in 0..10 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }
        let pushed_after_resub = sent_messages
            .lock()
            .unwrap()
            .iter()
            .filter(|(sid, msg)| {
                *sid == passive_session
                    && matches!(msg, GossipMessage::BroadcastMessagesFilterResult(_))
            })
            .count();
        ensure!(
            pushed_after_resub > pushed_after_unsub,
            "swarm gossip probe (#14): resubscribed peer did not receive new gossip"
        );
        self.coverage.hit("gossip_filter_unsubscribe_resubscribe");

        {
            let recorded = disconnects.lock().unwrap();
            ensure!(
                !recorded
                    .iter()
                    .any(|(pk, _)| *pk == honest_passive_pk || *pk == honest_active_pk),
                "swarm stale gossip probe: honest peer wrongfully banned/disconnected for stale spent CA: {recorded:?}"
            );
        }

        self.coverage.hit("gossip_stale_spent_announcement_no_ban");
        Ok(())
    }
}
