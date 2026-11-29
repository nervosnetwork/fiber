use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use anyhow::{ensure, Context, Result};
use ckb_sdk::rpc::ckb_indexer::{ScriptType, SearchKey, SearchMode};
use ckb_types::core::tx_pool::TxStatus;
use ckb_types::core::TransactionBuilder;
use ckb_types::packed::{Bytes, CellOutput, OutPoint};
use ckb_types::prelude::*;
use fiber_store::StorageBackend;
use fnn::cch::{CchError, CchOrderEvent, CchOrderStateMachine, CchOrderStore};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::gossip::GossipMessageStore;
use fnn::fiber::network::get_chain_hash;
use fnn::fiber::types::{BroadcastMessageWithTimestamp, Cursor};
use fnn::fiber::{Hash256, PaymentStatus, Privkey};
use fnn::fiber_types::{
    AnnouncedNodeName, CchInvoice, CchOrder, CchOrderStatus, CchReceiveBtcOrderCreation,
    FeatureVector, HashAlgorithm, NodeAnnouncement, UdtCfgInfos,
};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore, PreimageStore};
use fnn::simulation::{
    self, ByteRateLimitConfig, ChannelUpdateLimiter, ChannelUpdateLimiterKey,
    ChannelUpdateRateLimitConfig, GossipBanConfig, GossipPolicyConfig, GossipPolicyState,
    GossipViolation,
};
use fnn::store::actor::{StoreActor, StoreActorInitializationParameter, StoreActorMessage};
use fnn::store::store_impl::StoreChange;
use fnn::store::{open_store_with_migration, Store};
use ractor::Actor;
use secp256k1::SECP256K1;

use crate::chain::SimulatedChain;
use crate::sqlite_vfs::SimulatedDisk;

use super::Driver;

impl Driver {
    /// Deterministic subsystem suite exercising:
    /// - A: `StoreActor` backup/restore, `StoreChange` watcher, and zero-cache channel mode
    /// - B: `GossipPolicyState`, `ChannelUpdateLimiter`, and `GossipMessageStore` ordering/cursors
    /// - C: `CchOrderStateMachine` & `CchOrderStore` crash recovery and invalid-transition guards
    /// - D: CKB mempool lifecycle (`Pending -> Proposed -> Committed`), chain reorg, `-1111` tx-pool
    ///   conflict, and paginated `get_cells` cursor walks
    pub(super) fn subsystem_suite(&mut self, _seed: u64) -> Result<()> {
        self.verify_subsystem_store_actor_and_zero_cache()?;
        self.verify_subsystem_gossip_policy_and_cursors()?;
        self.verify_subsystem_cch_state_machine_recovery()?;
        self.verify_subsystem_ckb_mempool_reorg_and_pagination()?;
        self.runtime.note("subsystem_suite passed");
        Ok(())
    }

    fn verify_subsystem_store_actor_and_zero_cache(&mut self) -> Result<()> {
        let channel = self.open_channel()?;
        // Verify zero-cache mode (`store_channel_cache_capacity = Some(0)`): every read/write hits
        // SQLite directly with no published in-memory cache entry.
        let store_a = self.runtime.store(0)?;
        ensure!(
            simulation::cached_channel_matches_disk(&store_a, &channel).is_none(),
            "zero-cache node unexpectedly published an in-memory channel cache entry"
        );
        self.probe(&channel)?;
        self.runtime.crash(0);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(0);
        self.wait_online(0, 1, &channel)?;
        self.probe(&channel)?;

        // Exercise StoreChange watcher callbacks on an isolated scratch store.
        let watcher_dir = self.runtime.storage_root.join("subsystem-watcher-db");
        let _watcher_disk = SimulatedDisk::new(&watcher_dir).map_err(|e| anyhow::anyhow!(e))?;
        let mut watched_store =
            open_store_with_migration(&watcher_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = events.clone();
        watched_store.set_watcher(Arc::new(move |change: StoreChange| {
            let tag = match change {
                StoreChange::PutPreimage { .. } => "PutPreimage",
                StoreChange::PutCkbInvoiceStatus { .. } => "PutCkbInvoiceStatus",
                StoreChange::PutPaymentSession { .. } => "PutPaymentSession",
                StoreChange::PutAttempt { .. } => "PutAttempt",
            };
            events_cb.lock().unwrap().push(tag.to_owned());
        }));
        let preimage = Hash256::from([0x51; 32]);
        let key = Privkey::from([0x52; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(10_000))
            .payment_preimage(preimage)
            .payment_secret(Hash256::from([0x53; 32]))
            .payee_pub_key(key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &key.0))?;
        let payment_hash = *invoice.payment_hash();
        watched_store.insert_invoice(invoice, Some(preimage))?;
        watched_store.update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)?;
        watched_store.insert_preimage(payment_hash, preimage);
        {
            let recorded = events.lock().unwrap();
            ensure!(
                recorded.contains(&"PutCkbInvoiceStatus".to_owned())
                    && recorded.contains(&"PutPreimage".to_owned()),
                "StoreChange watcher missed expected events: {recorded:?}"
            );
        }

        // Exercise real StoreActor ForceBackup + RequestBackup (using tokio::time::Instant) and
        // Store::restore_db deterministic `.bak.<virtual_ts>` safety backup naming.
        let backup_root = self.runtime.storage_root.join("subsystem-backups");
        let key_dir = self.runtime.storage_root.join("subsystem-keys");
        std::fs::create_dir_all(&key_dir)?;
        let ckb_key = key_dir.join("key");
        let fiber_key = key_dir.join("sk");
        std::fs::write(&ckb_key, b"sim-ckb-key")?;
        std::fs::write(&fiber_key, b"sim-fiber-key")?;

        let store_for_backup = self.runtime.store(0)?;
        let ch_before_backup = store_for_backup
            .get_channel_actor_state(&channel)
            .context("node A missing channel before backup")?;

        let backup_root_clone = backup_root.clone();
        let ckb_key_clone = ckb_key.clone();
        let fiber_key_clone = fiber_key.clone();
        let raw_dir = self.runtime.storage_root.join("subsystem-backup-src");
        let _raw_disk = SimulatedDisk::new(&raw_dir).map_err(|e| anyhow::anyhow!(e))?;
        let raw_store = fiber_store::Store::open_db(&raw_dir).map_err(|e| anyhow::anyhow!(e))?;
        raw_store.put(
            b"channel/check",
            ch_before_backup.get_local_balance().to_le_bytes(),
        );

        // Advance virtual clock cleanly so backup timestamp is strictly deterministic.
        let expected_ts = self.clock_ms();
        let _backup_disk = SimulatedDisk::new(&backup_root).map_err(|e| anyhow::anyhow!(e))?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let backup_dir = rt.block_on(async {
            tokio::time::pause();
            let (actor, handle) = Actor::spawn(
                None,
                StoreActor::<fiber_store::Store>::new(),
                StoreActorInitializationParameter {
                    store: raw_store.clone(),
                    backup_path: backup_root_clone.clone(),
                    ckb_key_path: ckb_key_clone,
                    fiber_key_path: fiber_key_clone,
                    tenant_store_root: None,
                    backup_interval_hours: 24,
                },
            )
            .await?;
            actor.send_message(StoreActorMessage::RequestBackup)?;
            let force_res = ractor::call!(actor, StoreActorMessage::ForceBackup)?;
            force_res.map_err(|e| anyhow::anyhow!(e))?;
            actor.stop(None);
            let _ = handle.await;
            Ok::<_, anyhow::Error>(backup_root_clone.join(expected_ts.to_string()))
        })?;
        ensure!(
            backup_dir.join("data.sqlite").is_file()
                && backup_dir.join("key").is_file()
                && backup_dir.join("sk").is_file(),
            "StoreActor ForceBackup missing expected artifacts in {}",
            backup_dir.display()
        );

        // Restore over an existing DB directory and verify deterministic `.bak.<virtual_ts>` file.
        let restore_target = self.runtime.storage_root.join("subsystem-restore-target");
        let _restore_disk = SimulatedDisk::new(&restore_target).map_err(|e| anyhow::anyhow!(e))?;
        {
            let existing =
                fiber_store::Store::open_db(&restore_target).map_err(|e| anyhow::anyhow!(e))?;
            existing.put(b"channel/check", b"stale-data");
        }
        self.advance_clock_by(1_000);
        let restore_ts = self.clock_ms();
        fiber_store::Store::restore_db(&backup_dir, &restore_target)
            .map_err(|e| anyhow::anyhow!("restore_db failed: {e}"))?;
        let safety_bak = restore_target.join(format!("data.sqlite.bak.{restore_ts}"));
        ensure!(
            safety_bak.is_file(),
            "restore_db did not create deterministic virtual-clock safety backup {}",
            safety_bak.display()
        );
        let restored =
            fiber_store::Store::open_db(&restore_target).map_err(|e| anyhow::anyhow!(e))?;
        ensure!(
            restored.get(b"channel/check").as_deref()
                == Some(
                    ch_before_backup
                        .get_local_balance()
                        .to_le_bytes()
                        .as_slice()
                ),
            "restored SQLite store value did not match backed-up balance"
        );
        self.runtime
            .note("subsystem A StoreActor backup/restore/watcher/zero-cache verified");
        Ok(())
    }

    fn verify_subsystem_gossip_policy_and_cursors(&mut self) -> Result<()> {
        let store = self.runtime.store(0)?;
        let chain_hash = get_chain_hash();
        let base_ts = self.clock_ms();

        // 1. #1495 Timestamp ordering: newer NodeAnnouncement must not be overwritten by stale one.
        let node_key = Privkey::from([0x61; 32]);
        let node_pk = node_key.pubkey();
        let make_ann = |key: &Privkey, ts: u64, label: &str| {
            let mut name = [0u8; 32];
            let bytes = label.as_bytes();
            name[..bytes.len().min(32)].copy_from_slice(&bytes[..bytes.len().min(32)]);
            NodeAnnouncement::new_signed(
                AnnouncedNodeName(name),
                FeatureVector::default(),
                Vec::new(),
                key,
                chain_hash,
                ts,
                0,
                UdtCfgInfos(Vec::new()),
                label.to_owned(),
            )
        };
        let newer = make_ann(&node_key, base_ts + 5_000, "newer-v2");
        let stale = make_ann(&node_key, base_ts + 1_000, "stale-v1");
        store.save_node_announcement(newer);
        store.save_node_announcement(stale);
        ensure!(
            store.get_latest_node_announcement_timestamp(&node_pk) == Some(base_ts + 5_000),
            "stale NodeAnnouncement overwrote newer timestamp (#1495 regression)"
        );

        // 2. #1507 Cursor pagination across 12 + 2 dynamically inserted announcements.
        let mut expected_pks = BTreeSet::new();
        for idx in 1..=12u8 {
            let k = Privkey::from([0x70 + idx; 32]);
            expected_pks.insert(k.pubkey());
            store.save_node_announcement(make_ann(
                &k,
                base_ts + 10_000 + u64::from(idx) * 100,
                &format!("peer-{idx}"),
            ));
        }
        let mut cursor = Cursor::default();
        let mut seen_cursors = BTreeSet::new();
        let mut seen_pks = BTreeSet::new();
        let mut pages = 0usize;
        let mut mid_inserted = false;
        loop {
            let page = store.get_broadcast_messages(&cursor, 4);
            if page.is_empty() {
                break;
            }
            pages += 1;
            ensure!(pages <= 20, "gossip cursor pagination looped endlessly");
            for msg in &page {
                let c = msg.cursor();
                ensure!(
                    seen_cursors.insert(c.to_bytes()),
                    "gossip cursor pagination emitted duplicate cursor"
                );
                if let BroadcastMessageWithTimestamp::NodeAnnouncement(ann) = msg {
                    seen_pks.insert(ann.node_id);
                }
            }
            cursor = page.last().unwrap().cursor();
            if !mid_inserted && pages == 2 {
                mid_inserted = true;
                for extra in 13..=14u8 {
                    let k = Privkey::from([0x70 + extra; 32]);
                    expected_pks.insert(k.pubkey());
                    store.save_node_announcement(make_ann(
                        &k,
                        base_ts + 20_000 + u64::from(extra) * 100,
                        &format!("peer-{extra}"),
                    ));
                }
            }
        }
        for pk in &expected_pks {
            ensure!(
                seen_pks.contains(pk),
                "gossip cursor pagination skipped node announcement {pk:?}"
            );
        }

        // 3. #1460 GossipPolicyState ban threshold + virtual-clock unban + ChannelUpdateLimiter +
        //    outbound byte token bucket enforcement.
        let mut policy = GossipPolicyState::new(GossipPolicyConfig {
            ban: GossipBanConfig {
                threshold: 100,
                duration_ms: 60_000,
            },
            outbound_global: ByteRateLimitConfig {
                rate_bytes_per_sec: 1_000,
                burst_bytes: 2_000,
            },
            outbound_peer: ByteRateLimitConfig {
                rate_bytes_per_sec: 500,
                burst_bytes: 1_000,
            },
            outbound_delay_queue_capacity: 16,
            inbound_channel_update: ChannelUpdateRateLimitConfig {
                interval_ms: 10_000,
                burst: 2,
            },
        });
        let attacker = Privkey::from([0x88; 32]).pubkey();
        let mut now_ms = self.clock_ms();
        for _ in 0..3 {
            ensure!(
                !policy.record_violation(&attacker, GossipViolation::PolicyRejectedMessage, now_ms),
                "peer banned prematurely before reaching threshold 100"
            );
        }
        ensure!(
            policy.record_violation(&attacker, GossipViolation::PolicyRejectedMessage, now_ms),
            "peer was not banned on reaching threshold 100"
        );
        ensure!(policy.is_banned(&attacker, now_ms + 30_000));
        ensure!(!policy.is_banned(&attacker, now_ms + 61_000));

        ensure!(policy.allow_outbound_message(&attacker, 1_000, now_ms));
        ensure!(!policy.allow_outbound_message(&attacker, 500, now_ms));
        now_ms += 1_000;
        ensure!(policy.allow_outbound_message(&attacker, 500, now_ms));

        let mut limiter = ChannelUpdateLimiter::new(ChannelUpdateRateLimitConfig {
            interval_ms: 10_000,
            burst: 2,
        });
        let key = ChannelUpdateLimiterKey::new(attacker, OutPoint::default(), true);
        ensure!(limiter.try_acquire(&key, now_ms));
        ensure!(limiter.try_acquire(&key, now_ms));
        ensure!(!limiter.try_acquire(&key, now_ms));
        ensure!(limiter.try_acquire(&key, now_ms + 10_000));

        self.runtime
            .note("subsystem B GossipPolicyState/timestamp-order/cursor-pagination verified");
        Ok(())
    }

    fn verify_subsystem_cch_state_machine_recovery(&mut self) -> Result<()> {
        let cch_dir = self.runtime.storage_root.join("subsystem-cch-db");
        let _cch_disk = SimulatedDisk::new(&cch_dir).map_err(|e| anyhow::anyhow!(e))?;
        let store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;

        let preimage = Hash256::from([0x91; 32]);
        let wrong_preimage = Hash256::from([0x92; 32]);
        let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
        let invoice_key = Privkey::from([0x93; 32]);
        let fiber_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(100_000))
            .payment_hash(payment_hash)
            .hash_algorithm(HashAlgorithm::Sha256)
            .payee_pub_key(invoice_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &invoice_key.0))?;
        let now_secs = self.clock_ms() / 1_000;

        // 1. Durable intent persistence -> atomic promotion via `complete_receive_btc_order_creation`.
        let intent = CchReceiveBtcOrderCreation {
            created_at: now_secs,
            order_expiry_delta_seconds: 3_600,
            fiber_pay_req: fiber_invoice.to_string(),
            payment_hash,
            amount_sats: 100_000,
            fee_sats: 500,
            wrapped_btc_type_script: ckb_types::packed::Script::default().into(),
            btc_final_tlc_expiry_delta_blocks: 40,
            max_outgoing_fee_percentage: 50,
        };
        store.insert_receive_btc_order_creation(intent)?;
        ensure!(store.get_receive_btc_order_creation(&payment_hash).is_ok());

        let order = CchOrder {
            created_at: now_secs,
            expiry_delta_seconds: 3_600,
            wrapped_btc_type_script: ckb_types::packed::Script::default().into(),
            outgoing_pay_req: "lnbc-sim-dst".to_owned(),
            incoming_invoice: CchInvoice::Fiber(fiber_invoice),
            payment_hash,
            payment_preimage: None,
            amount_sats: 100_000,
            fee_sats: 500,
            status: CchOrderStatus::Pending,
            failure_reason: None,
        };
        store.complete_receive_btc_order_creation(order)?;
        ensure!(
            store.get_receive_btc_order_creation(&payment_hash).is_err(),
            "receive_btc creation intent was not atomically removed on completion"
        );
        drop(store);

        // 2. Reopen SQLite from disk (simulating abrupt crash/restart) and drive state machine.
        let store: Store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;
        let mut order = store.get_cch_order(&payment_hash)?;
        ensure!(order.status == CchOrderStatus::Pending);

        // #1546: OutgoingPaymentChanged rejected while Pending.
        let invalid = CchOrderStateMachine::apply(
            &mut order,
            CchOrderEvent::OutgoingPaymentChanged {
                status: PaymentStatus::Inflight,
                payment_preimage: None,
                failure_reason: None,
            },
        );
        ensure!(
            matches!(invalid, Err(CchError::InvalidTransition(..))),
            "CCH allowed outgoing transition while Pending: {invalid:?}"
        );

        // Pending -> IncomingAccepted -> OutgoingInFlight.
        ensure!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::IncomingInvoiceChanged {
                    status: CkbInvoiceStatus::Received,
                    failure_reason: None,
                },
            )? == Some(CchOrderStatus::IncomingAccepted)
        );
        ensure!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::OutgoingPaymentChanged {
                    status: PaymentStatus::Inflight,
                    payment_preimage: None,
                    failure_reason: None,
                },
            )? == Some(CchOrderStatus::OutgoingInFlight)
        );

        // #1573/#1602: Late incoming failure and stale Created event must be ignored while OutgoingInFlight.
        ensure!(CchOrderStateMachine::apply(
            &mut order,
            CchOrderEvent::IncomingInvoiceChanged {
                status: CkbInvoiceStatus::Cancelled,
                failure_reason: Some("late cancel".to_owned()),
            },
        )?
        .is_none());
        ensure!(CchOrderStateMachine::apply(
            &mut order,
            CchOrderEvent::OutgoingPaymentChanged {
                status: PaymentStatus::Created,
                payment_preimage: None,
                failure_reason: None,
            },
        )?
        .is_none());
        ensure!(order.status == CchOrderStatus::OutgoingInFlight);

        // #1498: Missing preimage or mismatched SHA-256 preimage must be rejected.
        ensure!(matches!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::OutgoingPaymentChanged {
                    status: PaymentStatus::Success,
                    payment_preimage: None,
                    failure_reason: None,
                },
            ),
            Err(CchError::SettledPaymentMissingPreimage)
        ));
        ensure!(matches!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::OutgoingPaymentChanged {
                    status: PaymentStatus::Success,
                    payment_preimage: Some(wrong_preimage),
                    failure_reason: None,
                },
            ),
            Err(CchError::PreimageHashMismatch)
        ));

        // Valid SHA-256 preimage completes OutgoingInFlight -> OutgoingSuccess -> Success.
        ensure!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::OutgoingPaymentChanged {
                    status: PaymentStatus::Success,
                    payment_preimage: Some(preimage),
                    failure_reason: None,
                },
            )? == Some(CchOrderStatus::OutgoingSuccess)
        );
        ensure!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::IncomingInvoiceChanged {
                    status: CkbInvoiceStatus::Paid,
                    failure_reason: None,
                },
            )? == Some(CchOrderStatus::Success)
        );
        store.update_cch_order(order);
        drop(store);

        let reopened: Store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;
        let reloaded = reopened.get_cch_order(&payment_hash)?;
        ensure!(
            reloaded.status == CchOrderStatus::Success
                && reloaded.payment_preimage == Some(preimage),
            "reloaded CCH order mismatch: {reloaded:?}"
        );
        self.runtime
            .note("subsystem C CCH state-machine persistence & crash recovery verified");
        Ok(())
    }

    fn verify_subsystem_ckb_mempool_reorg_and_pagination(&mut self) -> Result<()> {
        let lock = SimulatedChain::wallet_lock_script(Privkey::from([0xa5; 32]));
        let make_output = |cap: u64| {
            CellOutput::new_builder()
                .capacity(cap)
                .lock(lock.clone())
                .build()
        };
        let tx = TransactionBuilder::default()
            .outputs([
                make_output(100 * 100_000_000),
                make_output(200 * 100_000_000),
                make_output(300 * 100_000_000),
            ])
            .outputs_data([Bytes::default(), Bytes::default(), Bytes::default()])
            .build();
        let tx_hash: Hash256 = tx.hash().into();

        // 1. Mempool lifecycle: Pending -> Proposed -> Committed.
        self.runtime.chain.stage_pending_tx(tx);
        ensure!(matches!(
            self.runtime.chain.tx_status(tx_hash),
            Some(TxStatus::Pending)
        ));
        ensure!(self.runtime.chain.propose_staged_tx(tx_hash));
        ensure!(matches!(
            self.runtime.chain.tx_status(tx_hash),
            Some(TxStatus::Proposed)
        ));
        self.runtime
            .chain
            .commit_staged_tx(tx_hash)
            .map_err(|e| anyhow::anyhow!("commit staged tx: {e}"))?;
        let Some(TxStatus::Committed(num1, hash1, _)) = self.runtime.chain.tx_status(tx_hash)
        else {
            anyhow::bail!("staged tx did not reach Committed");
        };

        // 2. Deterministic chain reorg reverting Committed -> Pending -> re-committed on new block.
        self.advance_clock_by(10_000);
        ensure!(self.runtime.chain.reorg_committed_tx(tx_hash));
        ensure!(matches!(
            self.runtime.chain.tx_status(tx_hash),
            Some(TxStatus::Pending)
        ));
        self.runtime
            .chain
            .commit_staged_tx(tx_hash)
            .map_err(|e| anyhow::anyhow!("re-commit reorged tx: {e}"))?;
        let Some(TxStatus::Committed(num2, hash2, _)) = self.runtime.chain.tx_status(tx_hash)
        else {
            anyhow::bail!("reorged tx did not re-commit");
        };
        ensure!(
            num2 > num1 && hash2 != hash1,
            "reorg re-commit did not land on a distinct block (before={num1}/{hash1:?}, after={num2}/{hash2:?})"
        );

        // 3. `-1111` tx-pool conflict injection and clean retry.
        let tx2 = TransactionBuilder::default()
            .output(make_output(400 * 100_000_000))
            .output_data(Bytes::default())
            .build();
        let tx2_hash: Hash256 = tx2.hash().into();
        self.runtime.chain.arm_tx_pool_conflict(tx2_hash);
        let conflict_err = self
            .runtime
            .chain
            .submit_tx(tx2.clone())
            .expect_err("armed -1111 tx-pool conflict must fail");
        ensure!(
            conflict_err.to_string().contains("-1111")
                || conflict_err.to_string().contains("PoolRejected"),
            "unexpected tx-pool conflict error: {conflict_err}"
        );
        self.runtime
            .chain
            .submit_tx(tx2)
            .map_err(|e| anyhow::anyhow!("retry after -1111 failed: {e}"))?;

        // 4. Paginated cell-search cursor stress (limit=1 across all 4 live cells).
        let search_key = SearchKey {
            script: lock.into(),
            script_type: ScriptType::Lock,
            script_search_mode: Some(SearchMode::Exact),
            filter: None,
            with_data: Some(true),
            group_by_transaction: None,
        };
        let full = self
            .runtime
            .chain
            .query_cells_paginated(&search_key, 100, None);
        ensure!(
            full.objects.len() == 4,
            "expected 4 live cells under test lock, got {}",
            full.objects.len()
        );
        let mut cursor = None;
        let mut seen = BTreeSet::new();
        for _ in 0..10 {
            let page = self
                .runtime
                .chain
                .query_cells_paginated(&search_key, 1, cursor);
            if page.objects.is_empty() {
                break;
            }
            for cell in &page.objects {
                let op: OutPoint = cell.out_point.clone().into();
                ensure!(
                    seen.insert(op.as_bytes().to_vec()),
                    "paginated get_cells returned duplicate outpoint"
                );
            }
            if page.last_cursor.is_empty() {
                break;
            }
            cursor = Some(page.last_cursor);
        }
        ensure!(
            seen.len() == 4,
            "paginated get_cells(limit=1) returned {} unique cells, expected 4",
            seen.len()
        );
        self.runtime
            .note("subsystem D CKB mempool/reorg/-1111/pagination verified");
        Ok(())
    }
}
