use std::time::Duration;

use clap_serde_derive::ClapSerde;
use ractor::call;
use secp256k1::{PublicKey, Secp256k1, SecretKey, SECP256K1};

use crate::fiber::channel::ChannelActorStateStore;
use crate::fiber::graph::NetworkGraphStateStore;
use crate::fiber::network::{
    DebugEvent, FiberActorCommand, FiberActorRef, OpenChannelCommand, PeerDisconnectReason,
    PublicNetworkCommand,
};
use crate::fiber::payment::{SendPaymentCommand, SendPaymentDataExt};
use crate::fiber::types::Privkey;
use crate::fiber::NetworkActorMessage;
use crate::gen_rand_fiber_public_key;
use crate::gen_rand_sha256_hash;
use crate::invoice::{CkbInvoice, Currency, InvoiceBuilder, PreimageStore};
use crate::rpc::invoice::{InvoiceBackend, InvoiceRpcServerImpl, NewInvoiceParams};
use crate::test_utils::{
    establish_channel_between_nodes, init_tracing, wait_for_network_graph_update,
    wait_until_node_supports_trampoline_routing, ChannelParameters, NetworkNode,
    NetworkNodeConfigBuilder, HUGE_CKB_AMOUNT, MIN_RESERVED_CKB,
};
use crate::FiberConfig;
use crate::NetworkServiceEvent;
use ckb_types::packed::OutPoint;
use ckb_types::prelude::{Builder, Entity, Pack};
use fiber_types::HopHint;
use fiber_types::{ChannelState, Hash256, SendPaymentData};

fn sample_pubkey_hex() -> (String, crate::fiber::types::Pubkey) {
    let pubkey = Privkey::from_slice(&[7u8; 32]).pubkey();
    (hex::encode(pubkey.serialize()), pubkey)
}

async fn wait_for_local_balance(node: &NetworkNode, channel_id: Hash256, expected: u128) -> u128 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let bal = node.get_local_balance_from_channel(channel_id);
        if bal == expected || tokio::time::Instant::now() >= deadline {
            return bal;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_total_local_balance(
    node: &NetworkNode,
    channel_ids: &[Hash256],
    expected: u128,
) -> u128 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let bal: u128 = channel_ids
            .iter()
            .map(|id| node.get_local_balance_from_channel(*id))
            .sum();
        if bal == expected || tokio::time::Instant::now() >= deadline {
            return bal;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn test_jit_config_defaults_do_not_advertise() {
    let config = FiberConfig::default();
    assert!(config.jit_lsp_pubkey().is_none());
    assert!(!config.jit_service_enabled());
    assert!(config.jit_open_fee().is_none());
    assert!(!config.jit_channel_config().open_fee_required());
    assert_eq!(config.jit_min_amount(), 0);
    assert_eq!(config.jit_max_funding(), 0);
    assert_eq!(config.jit_inbound_cushion(), 0);
    assert!(config.jit_max_amount().is_none());
    assert!(config.jit_max_open_fee().is_none());
    assert_eq!(config.jit_max_inflight_opens(), 8);
    assert!(config.jit_udts().is_empty());
    let funded = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            service_enabled: Some(true),
            max_funding: Some(1),
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    assert!(funded.jit_channel_config().open_fee_required());
    let priced = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            open_fee: Some(0),
            ..funded.jit.clone()
        },
        ..funded
    };
    assert!(!priced.jit_channel_config().open_fee_required());
    assert!(!config.jit_channel_advertised());
    assert!(!config.gen_node_features().supports_jit_channel());
}

#[test]
fn test_jit_config_receiver_pubkey_advertises_feature() {
    let (hex_pk, pubkey) = sample_pubkey_hex();
    let yaml = format!("jit:\n  lsp_pubkey: {hex_pk}\n");
    let opt: <FiberConfig as ClapSerde>::Opt =
        serde_yaml::from_str(&yaml).expect("parse fiber config");
    let config = FiberConfig::from(opt);
    assert_eq!(config.jit_lsp_pubkey(), Some(pubkey));
    assert!(config.jit_channel_advertised());
    let features = config.gen_node_features();
    assert!(features.supports_jit_channel());
    assert!(!features.requires_jit_channel());
}

#[test]
fn test_jit_config_service_yaml() {
    let yaml = r#"
jit:
  service_enabled: true
  open_fee: 1000
  min_amount: 50
  max_funding: 25000000000
  inbound_cushion: 900
  max_amount: 500
  max_open_fee: 40
  max_inflight_opens: 3
"#;
    let opt: <FiberConfig as ClapSerde>::Opt =
        serde_yaml::from_str(yaml).expect("parse fiber config");
    let config = FiberConfig::from(opt);
    assert!(config.jit_service_enabled());
    assert_eq!(config.jit_open_fee(), Some(1000));
    assert_eq!(config.jit_min_amount(), 50);
    assert_eq!(config.jit_max_funding(), 25_000_000_000);
    assert_eq!(config.jit_inbound_cushion(), 900);
    assert_eq!(config.jit_max_amount(), Some(500));
    assert_eq!(config.jit_max_open_fee(), Some(40));
    assert_eq!(config.jit_max_inflight_opens(), 3);
    assert!(config.jit_channel_advertised());
    assert!(config.gen_node_features().supports_jit_channel());
}

#[test]
fn test_jit_config_pubkey_accepts_0x_prefix() {
    let (hex_pk, pubkey) = sample_pubkey_hex();
    let yaml = format!("jit:\n  lsp_pubkey: 0x{hex_pk}\n");
    let opt: <FiberConfig as ClapSerde>::Opt =
        serde_yaml::from_str(&yaml).expect("parse fiber config");
    let config = FiberConfig::from(opt);
    assert_eq!(config.jit_lsp_pubkey(), Some(pubkey));
    assert!(config.validate().is_ok());
}

fn jit_udt_script() -> ckb_types::packed::Script {
    ckb_types::packed::Script::new_builder()
        .args([9u8; 32].as_slice())
        .build()
}

fn other_udt_script() -> ckb_types::packed::Script {
    ckb_types::packed::Script::new_builder()
        .args([8u8; 32].as_slice())
        .build()
}

fn third_udt_script() -> ckb_types::packed::Script {
    ckb_types::packed::Script::new_builder()
        .args([7u8; 32].as_slice())
        .build()
}

fn jit_udt_cfg(
    name: &str,
    min_amount: Option<u128>,
    max_funding: Option<u128>,
    ckb_capacity: Option<u64>,
    max_amount: Option<u128>,
) -> crate::fiber::config::JitUdtConfig {
    crate::fiber::config::JitUdtConfig {
        name: name.to_string(),
        min_amount,
        max_funding,
        ckb_capacity,
        max_amount,
    }
}

#[test]
fn test_jit_config_udts_yaml_and_whitelist_validation() {
    let script_a = jit_udt_script();
    let script_b = other_udt_script();
    let yaml = r#"
jit:
  service_enabled: true
  udts:
    - name: JIT UDT A
      min_amount: 11
      max_funding: 42
      ckb_capacity: 99
      max_amount: 500
    - name: JIT UDT B
      min_amount: 22
      max_funding: 84
      ckb_capacity: 199
      max_amount: 1000
"#;
    let opt: <FiberConfig as ClapSerde>::Opt =
        serde_yaml::from_str(yaml).expect("parse fiber config");
    let config = FiberConfig::from(opt);
    assert_eq!(config.jit_udts().len(), 2);
    assert!(config.validate().is_ok());

    let services = [
        crate::config::Service::FIBER,
        crate::config::Service::CkbChain,
    ];

    // Missing whitelist must fail.
    let missing_whitelist = crate::ckb::CkbConfig::default();
    let err = crate::config::validate_jit_udt_whitelist(&config, &missing_whitelist, &services)
        .unwrap_err();
    assert!(
        err.contains("udt_whitelist"),
        "expected whitelist error: {err}"
    );

    let entry_a = fiber_types::UdtArgInfo {
        name: "JIT UDT A".to_string(),
        script: fiber_types::UdtScript {
            code_hash: ckb_types::H256::default(),
            hash_type: ckb_types::core::ScriptHashType::Data,
            args: format!("0x{}", hex::encode([9u8; 32])),
        },
        auto_accept_amount: None,
        cell_deps: vec![],
    };
    let entry_b = fiber_types::UdtArgInfo {
        name: "JIT UDT B".to_string(),
        script: fiber_types::UdtScript {
            code_hash: ckb_types::H256::default(),
            hash_type: ckb_types::core::ScriptHashType::Data,
            args: format!("0x{}", hex::encode([8u8; 32])),
        },
        auto_accept_amount: None,
        cell_deps: vec![],
    };

    let matching_whitelist = crate::ckb::CkbConfig {
        udt_whitelist: Some(fiber_types::UdtCfgInfos(vec![
            entry_a.clone(),
            entry_b.clone(),
        ])),
        ..Default::default()
    };
    assert!(
        crate::config::validate_jit_udt_whitelist(&config, &matching_whitelist, &services).is_ok()
    );
    let resolved = config
        .jit_channel_config_with_whitelist(matching_whitelist.udt_whitelist.as_ref().unwrap());
    let policy_a = resolved.udt_policy(&script_a).expect("UDT A policy");
    assert_eq!(policy_a.min_amount, 11);
    assert_eq!(policy_a.max_funding, 42);
    assert_eq!(policy_a.ckb_capacity, 99);
    assert_eq!(policy_a.max_amount, Some(500));
    let policy_b = resolved.udt_policy(&script_b).expect("UDT B policy");
    assert_eq!(policy_b.min_amount, 22);
    assert_eq!(policy_b.max_funding, 84);
    assert_eq!(policy_b.ckb_capacity, 199);
    assert_eq!(policy_b.max_amount, Some(1000));

    // Unknown UDT name fails.
    let unknown_cfg = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            udts: vec![jit_udt_cfg("UNKNOWN", None, Some(1), Some(1), None)],
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    let err =
        crate::config::validate_jit_udt_whitelist(&unknown_cfg, &matching_whitelist, &services)
            .unwrap_err();
    assert!(err.contains("UNKNOWN"), "unexpected error: {err}");

    // Duplicate UDT name in fiber.jit.udts fails validate() and resolve_udts().
    let dup_jit_cfg = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            udts: vec![
                jit_udt_cfg("JIT UDT A", None, Some(1), Some(1), None),
                jit_udt_cfg("JIT UDT A", None, Some(2), Some(2), None),
            ],
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    assert!(dup_jit_cfg.validate().unwrap_err().contains("duplicate"));
    assert!(crate::config::validate_jit_udt_whitelist(
        &dup_jit_cfg,
        &matching_whitelist,
        &services
    )
    .unwrap_err()
    .contains("duplicate"));

    // Ambiguous duplicate UDT name in ckb.udt_whitelist fails.
    let ambig_whitelist = crate::ckb::CkbConfig {
        udt_whitelist: Some(fiber_types::UdtCfgInfos(vec![
            entry_a.clone(),
            entry_a.clone(),
        ])),
        ..Default::default()
    };
    let single_a_cfg = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            udts: vec![jit_udt_cfg("JIT UDT A", None, Some(1), Some(1), None)],
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    assert!(
        crate::config::validate_jit_udt_whitelist(&single_a_cfg, &ambig_whitelist, &services)
            .unwrap_err()
            .contains("ambiguous")
    );

    // Regex / non-concrete args in ckb.udt_whitelist fail.
    for bad_args in ["", "0x.*", "0xabc", "0xzz"] {
        let regex_whitelist = crate::ckb::CkbConfig {
            udt_whitelist: Some(fiber_types::UdtCfgInfos(vec![fiber_types::UdtArgInfo {
                name: "RegexUDT".to_string(),
                script: fiber_types::UdtScript {
                    code_hash: ckb_types::H256::default(),
                    hash_type: ckb_types::core::ScriptHashType::Data,
                    args: bad_args.to_string(),
                },
                auto_accept_amount: None,
                cell_deps: vec![],
            }])),
            ..Default::default()
        };
        let regex_cfg = FiberConfig {
            jit: crate::fiber::config::JitConfig {
                udts: vec![jit_udt_cfg("RegexUDT", None, Some(1), Some(1), None)],
                ..Default::default()
            },
            ..FiberConfig::default()
        };
        let err =
            crate::config::validate_jit_udt_whitelist(&regex_cfg, &regex_whitelist, &services)
                .unwrap_err();
        assert!(
            err.contains("regex") || err.contains("concrete"),
            "unexpected error for '{bad_args}': {err}"
        );
    }

    // Two distinct whitelist names resolving to the exact same script fail.
    let mut entry_a_alias = entry_a.clone();
    entry_a_alias.name = "JIT UDT A ALIAS".to_string();
    let alias_whitelist = crate::ckb::CkbConfig {
        udt_whitelist: Some(fiber_types::UdtCfgInfos(vec![entry_a, entry_a_alias])),
        ..Default::default()
    };
    let alias_cfg = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            udts: vec![
                jit_udt_cfg("JIT UDT A", None, Some(1), Some(1), None),
                jit_udt_cfg("JIT UDT A ALIAS", None, Some(1), Some(1), None),
            ],
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    assert!(
        crate::config::validate_jit_udt_whitelist(&alias_cfg, &alias_whitelist, &services)
            .unwrap_err()
            .contains("duplicate UDT type script")
    );
}

#[test]
fn test_jit_config_rejects_invalid_lsp_pubkey() {
    let config = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            lsp_pubkey: Some("not-a-key".to_string()),
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    let err = config.validate().unwrap_err();
    assert!(
        err.contains("fiber.jit.lsp_pubkey"),
        "the error names the field: {err}"
    );
    assert!(config.jit_lsp_pubkey().is_none());
}

async fn start_jit_lsp() -> NetworkNode {
    start_jit_lsp_with_fee(0).await
}

async fn start_jit_lsp_with_fee(open_fee: u128) -> NetworkNode {
    NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                // Above zero so a CKB JIT open must keep this minimum.
                // UDT opens do not inherit it. Every CKB payment in these tests is larger.
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await
}

async fn start_jit_receiver(lsp_pubkey: crate::fiber::types::Pubkey) -> NetworkNode {
    start_jit_receiver_with_cap(lsp_pubkey, Some(u128::MAX)).await
}

async fn wait_jit_registration(receiver: &mut NetworkNode, lsp: &mut NetworkNode) {
    receiver.expect_debug_event("JitChannelRegisterSent").await;
    lsp.expect_debug_event("JitChannelRegistered").await;
    receiver
        .expect_debug_event("JitChannelRegisterAccepted")
        .await;
}

async fn start_jit_receiver_with_cap(
    lsp_pubkey: crate::fiber::types::Pubkey,
    max_amount: Option<u128>,
) -> NetworkNode {
    let hex_pk = hex::encode(lsp_pubkey.serialize());
    NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-receiver".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = max_amount;
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await
}

#[tokio::test]
async fn test_jit_register_on_connect() {
    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let _ = new_receiver_jit_invoice(&receiver, 10_000_000_000).await;
}

#[tokio::test]
async fn test_jit_register_rejected_when_service_disabled() {
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-lsp-disabled".to_string()))
            .build(),
    )
    .await;
    let mut features = lsp.node_info().await.features;
    features.set_jit_channel_optional();
    lsp.update_node_features_and_wait(features).await;

    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-receiver".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                // Valid opens also meet the normal auto-accept minimum.
                config.auto_accept_channel_ckb_funding_amount = Some(0);
            })
            .build(),
    )
    .await;
    receiver.connect_to(&mut lsp).await;
    receiver.expect_debug_event("JitChannelRegisterSent").await;
    lsp.expect_debug_event("JitChannelRegisterRejected").await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: MIN_RESERVED_CKB + 10_000_000_000,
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
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel");
    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _)
                    if *pubkey == lsp.pubkey
            )
        })
        .await;
}

#[tokio::test]
async fn test_jit_unregister_on_disconnect() {
    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let _ = new_receiver_jit_invoice(&receiver, 10_000_000_000).await;

    lsp.network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::DisconnectPeer(
                receiver.pubkey,
                PeerDisconnectReason::Requested,
                None,
            ),
        ))
        .expect("lsp alive");
    lsp.expect_debug_event("JitChannelUnregistered").await;
}

#[tokio::test]
async fn test_jit_new_invoice_embeds_liquidity_provider() {
    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let _ = new_receiver_jit_invoice(&receiver, 10_000_000_000).await;
    let rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    let result = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: 1000,
            description: Some("jit".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await
        .expect("new invoice");

    let invoice: CkbInvoice = result.invoice_address.parse().unwrap();
    assert_eq!(
        invoice.trampoline_route_hint().copied().map(Into::into),
        Some(lsp.pubkey)
    );
    assert_eq!(invoice.jit_open_fee(), None);
    assert!(invoice.allow_trampoline_routing());

    let opted_out = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: 1000,
            description: Some("direct".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: Some(false),
        })
        .await
        .expect("direct invoice");
    let opted_out: CkbInvoice = opted_out.invoice_address.parse().unwrap();
    assert!(opted_out.trampoline_route_hint().is_none());
    assert!(opted_out.jit_open_fee().is_none());
    assert!(!opted_out.allow_trampoline_routing());

    let mpp_rejected = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: 1000,
            description: Some("mpp".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: Some(true),
            allow_trampoline_routing: None,
        })
        .await;
    assert!(mpp_rejected.is_err());
}

fn signed_jit_invoice(payee_sk: &SecretKey, payee_pk: PublicKey, lsp_pk: PublicKey) -> CkbInvoice {
    InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pk)
        .trampoline_route_hint(lsp_pk)
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, payee_sk))
        .expect("build jit invoice")
}

#[test]
fn test_send_payment_uses_invoice_liquidity_provider_as_trampoline_hop() {
    let (payee_sk, payee_pk) = crate::gen_rand_secp256k1_keypair_tuple();
    let lsp_pk: PublicKey = crate::gen_rand_fiber_public_key().into();
    let other_hop: PublicKey = crate::gen_rand_fiber_public_key().into();
    let invoice = signed_jit_invoice(&payee_sk, payee_pk, lsp_pk);

    let payment = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("build payment");
    assert_eq!(
        payment.trampoline_hops.as_deref(),
        Some([lsp_pk.into()].as_slice())
    );

    let payment = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![other_hop.into()]),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("build payment with explicit hops");
    assert_eq!(
        payment.trampoline_hops.as_deref(),
        Some([other_hop.into()].as_slice())
    );

    let quoted = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pk)
        .trampoline_route_hint(lsp_pk)
        .allow_trampoline_routing(true)
        .jit_open_fee(50_000)
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &payee_sk))
        .expect("build quoted jit invoice");
    let mismatch = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(quoted.to_string()),
            trampoline_hops: Some(vec![other_hop.into()]),
            max_fee_amount: Some(60_000),
            ..Default::default()
        },
        Currency::Fibd,
    );
    assert!(mismatch
        .expect_err("open fee paid to a different hop")
        .contains("trampoline route hint"));

    let udt_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pk)
        .trampoline_route_hint(lsp_pk)
        .allow_trampoline_routing(true)
        .jit_open_fee(50_000)
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &payee_sk))
        .expect("build quoted jit invoice");
    let udt_payment = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(udt_invoice.to_string()),
            udt_type_script: Some(ckb_types::packed::Script::default()),
            max_fee_amount: Some(60_000),
            ..Default::default()
        },
        Currency::Fibd,
    );
    assert!(udt_payment
        .expect_err("UDT payment must not quote a CKB JIT open fee")
        .contains("only valid for CKB"));
}

#[test]
fn test_udt_invoice_with_nonzero_jit_open_fee_is_rejected() {
    let (payee_sk, payee_pk) = crate::gen_rand_secp256k1_keypair_tuple();
    let lsp_pk: PublicKey = crate::gen_rand_fiber_public_key().into();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pk)
        .udt_type_script(jit_udt_script())
        .trampoline_route_hint(lsp_pk)
        .allow_trampoline_routing(true)
        .jit_open_fee(50_000)
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &payee_sk))
        .expect("build udt invoice");
    let payment = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        },
        Currency::Fibd,
    );
    assert!(payment
        .expect_err("a UDT invoice must not carry a non-zero JIT open fee")
        .contains("only valid for CKB"));
}

#[test]
fn test_send_payment_uses_jit_hop_hint_without_liquidity_provider() {
    let (payee_sk, payee_pk) = crate::gen_rand_secp256k1_keypair_tuple();
    let lsp_pk: PublicKey = crate::gen_rand_fiber_public_key().into();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pk)
        .allow_trampoline_routing(true)
        .jit_open_fee(50_000)
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &payee_sk))
        .expect("build jit invoice");

    let hinted_only = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(60_000),
            ..Default::default()
        },
        Currency::Fibd,
    );
    assert!(hinted_only
        .expect_err("open fee without a trampoline route hint")
        .contains("trampoline route hint"));

    let quoted = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pk)
        .trampoline_route_hint(lsp_pk)
        .allow_trampoline_routing(true)
        .jit_open_fee(50_000)
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &payee_sk))
        .expect("build quoted jit invoice");
    let implicit = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(quoted.to_string()),
            ..Default::default()
        },
        Currency::Fibd,
    );
    assert!(implicit
        .expect_err("open fee without an explicit fee cap")
        .contains("max_fee_amount"));

    let payment = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(quoted.to_string()),
            max_fee_amount: Some(100_000),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("build payment");
    assert_eq!(
        payment.trampoline_hops.as_deref(),
        Some([lsp_pk.into()].as_slice())
    );
    assert!(payment.hop_hints.is_empty());
    // Routing allowance is 0.5% of (amount + open fee), and it cannot raise the payer cap.
    assert_eq!(payment.max_fee_amount, Some(50_255));

    let capped = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(quoted.to_string()),
            max_fee_amount: Some(60_000),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("cap above the quote");
    assert_eq!(capped.max_fee_amount, Some(50_255));

    let rejected = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(quoted.to_string()),
            max_fee_amount: Some(10),
            ..Default::default()
        },
        Currency::Fibd,
    );
    assert!(rejected
        .expect_err("fee below invoice")
        .contains("JIT open fee"));

    let rate_rejected = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(quoted.to_string()),
            max_fee_rate: Some(1),
            ..Default::default()
        },
        Currency::Fibd,
    );
    assert!(rate_rejected
        .expect_err("rate below invoice")
        .contains("JIT open fee"));

    let direct = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pk)
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &payee_sk))
        .expect("build direct invoice");
    let hinted = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(direct.to_string()),
            hop_hints: Some(vec![HopHint {
                pubkey: lsp_pk.into(),
                channel_outpoint: OutPoint::default(),
                fee_rate: 0,
                tlc_expiry_delta: 0,
            }]),
            ..Default::default()
        },
        Currency::Fibd,
    );
    assert!(hinted
        .expect_err("sentinel hint on an invoice that disallows trampoline")
        .contains("hop hints"));

    let huge_fee = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pk)
        .trampoline_route_hint(lsp_pk)
        .allow_trampoline_routing(true)
        .jit_open_fee(100_000_000_001)
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &payee_sk))
        .expect("build huge fee invoice");
    let huge = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(huge_fee.to_string()),
            ..Default::default()
        },
        Currency::Fibd,
    );
    assert!(huge
        .expect_err("open fee without an explicit fee cap")
        .contains("max_fee_amount"));
    let explicit = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(huge_fee.to_string()),
            max_fee_amount: Some(100_000_000_001),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("explicit fee cap opts into the quote");
    assert_eq!(explicit.max_fee_amount, Some(100_000_000_001));
}

#[tokio::test]
async fn test_jit_invoice_quotes_lsp_open_fee() {
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-lsp-fee".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(2_500);
            })
            .build(),
    )
    .await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    let result = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: 1000,
            description: Some("jit fee".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await
        .expect("new invoice");
    let invoice: CkbInvoice = result.invoice_address.parse().unwrap();
    assert_eq!(invoice.jit_open_fee(), Some(2_500));
    assert_eq!(
        invoice.trampoline_route_hint().copied().map(Into::into),
        Some(lsp.pubkey)
    );

    // The same node also creates hosted invoices. Those name Public T and do
    // not quote a JIT open fee, even though JIT terms are available.
    let hosted = InvoiceBackend::new_fiber(
        receiver.store.clone(),
        Some(FiberActorRef::from_network(&receiver.network_actor)),
        Some(receiver.fiber_config.clone()),
    )
    .with_trampoline_route_hint(lsp.pubkey.into());
    let hosted_invoice = hosted
        .new_invoice(NewInvoiceParams {
            amount: 1000,
            description: Some("hosted".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await
        .expect("hosted invoice");
    let hosted_invoice: CkbInvoice = hosted_invoice.invoice_address.parse().unwrap();
    assert!(hosted_invoice.jit_open_fee().is_none());
    assert_eq!(
        hosted_invoice
            .trampoline_route_hint()
            .copied()
            .map(Into::into),
        Some(lsp.pubkey)
    );
    assert!(hosted_invoice.allow_trampoline_routing());
}

#[tokio::test]
async fn test_jit_funded_service_without_open_fee_rejects_registration() {
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-lsp-no-fee".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
            })
            .build(),
    )
    .await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    receiver.expect_debug_event("JitChannelRegisterSent").await;
    lsp.expect_debug_event("JitChannelRegisterRejected").await;
}

#[tokio::test]
async fn test_jit_receiver_auto_accepts_reserve_only_channel_from_lsp() {
    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let _ = new_receiver_jit_invoice(&receiver, 10_000_000_000).await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: MIN_RESERVED_CKB + 10_000_000_000,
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
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel");

    let channel_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    assert_ne!(
        receiver.get_channel_actor_state(channel_id).state,
        ChannelState::ChannelReady
    );

    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelReady(pubkey, id, _)
                    if *pubkey == lsp.pubkey && *id == channel_id
            )
        })
        .await;
    lsp.expect_event(|event| {
        matches!(
            event,
            NetworkServiceEvent::ChannelReady(pubkey, id, _)
                if *pubkey == receiver.pubkey && *id == channel_id
        )
    })
    .await;

    let receiver_state = receiver.get_channel_actor_state(channel_id);
    assert_eq!(receiver_state.state, ChannelState::ChannelReady);
    assert!(!receiver_state.is_public());
    assert!(!receiver_state.is_one_way);
    assert_eq!(receiver.get_local_balance_from_channel(channel_id), 0);
}

#[tokio::test]
async fn test_jit_receiver_rejects_one_way_open_from_lsp() {
    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let _ = new_receiver_jit_invoice(&receiver, 10_000_000_000).await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: true,
                shutdown_script: None,
                funding_amount: MIN_RESERVED_CKB + 10_000_000_000,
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
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel");
    receiver.expect_debug_event("ChannelAutoAcceptFailed").await;
}

#[tokio::test]
async fn test_jit_receiver_does_not_auto_accept_open_from_other_peer() {
    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let _ = new_receiver_jit_invoice(&receiver, 10_000_000_000).await;

    let mut other = NetworkNode::new_with_node_name("other").await;
    other.connect_to(&mut receiver).await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: MIN_RESERVED_CKB + 10_000_000_000,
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
            rpc_reply,
        ))
    };
    call!(other.network_actor, message)
        .expect("other alive")
        .expect("open channel");

    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _)
                    if *pubkey == other.pubkey
            )
        })
        .await;
    receiver.expect_debug_event("ChannelAutoAcceptFailed").await;
}

#[tokio::test]
async fn test_jit_receiver_does_not_auto_accept_public_open_from_lsp() {
    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let _ = new_receiver_jit_invoice(&receiver, 10_000_000_000).await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: true,
                one_way: false,
                shutdown_script: None,
                funding_amount: MIN_RESERVED_CKB + 10_000_000_000,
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
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel");

    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _)
                    if *pubkey == lsp.pubkey
            )
        })
        .await;
    receiver.expect_debug_event("ChannelAutoAcceptFailed").await;
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
}

#[tokio::test]
async fn test_jit_receiver_rejects_open_above_max_amount() {
    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver_with_cap(lsp.pubkey, Some(1_000)).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: MIN_RESERVED_CKB + 10_000_000_000,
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
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel");

    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _)
                    if *pubkey == lsp.pubkey
            )
        })
        .await;
    receiver.expect_debug_event("ChannelAutoAcceptFailed").await;
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
}

async fn new_receiver_jit_invoice(receiver: &NetworkNode, amount: u128) -> CkbInvoice {
    let rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    let result = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount,
            description: Some("jit".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await
        .expect("new invoice");
    result.invoice_address.parse().unwrap()
}

fn channel_ids_with_peer(node: &NetworkNode, peer: crate::fiber::types::Pubkey) -> Vec<Hash256> {
    node.store.get_channel_ids_by_pubkey(&peer)
}

async fn start_jit_payment_nodes() -> (NetworkNode, NetworkNode, NetworkNode) {
    start_jit_payment_nodes_with_fee(0).await
}

async fn start_jit_payment_nodes_with_fee(
    open_fee: u128,
) -> (NetworkNode, NetworkNode, NetworkNode) {
    let mut lsp = start_jit_lsp_with_fee(open_fee).await;
    let mut payer = NetworkNode::new_with_node_name("jit-payer").await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    (payer, lsp, receiver)
}

#[tokio::test]
async fn test_jit_payment_opens_private_channel_and_succeeds() {
    init_tracing();

    let (payer, mut lsp, mut receiver) = start_jit_payment_nodes().await;
    let amount = 1000;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    let payment_hash = res.payment_hash;

    let channel_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    assert_ne!(
        receiver.get_channel_actor_state(channel_id).state,
        ChannelState::ChannelReady
    );

    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelReady(pubkey, id, _)
                    if *pubkey == lsp.pubkey && *id == channel_id
            )
        })
        .await;
    lsp.expect_event(|event| {
        matches!(
            event,
            NetworkServiceEvent::ChannelReady(pubkey, id, _)
                if *pubkey == receiver.pubkey && *id == channel_id
        )
    })
    .await;

    payer.wait_until_success(payment_hash).await;

    let receiver_state = receiver.get_channel_actor_state(channel_id);
    assert_eq!(receiver_state.state, ChannelState::ChannelReady);
    assert!(!receiver_state.is_public());
    assert!(!receiver_state.is_one_way);
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);
    assert_eq!(
        lsp.get_channel_actor_state(channel_id)
            .local_tlc_info
            .tlc_minimum_value,
        500,
        "a CKB JIT channel keeps the node's TLC minimum"
    );
}

#[tokio::test]
async fn test_jit_payment_retries_after_open_fee_refusal() {
    init_tracing();

    let open_fee = 2_500;
    let (payer, lsp, mut receiver) = start_jit_payment_nodes_with_fee(open_fee).await;
    let amount = 1000;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(invoice.jit_open_fee(), Some(open_fee));

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    let payment_hash = res.payment_hash;

    let channel_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelReady(pubkey, id, _)
                    if *pubkey == lsp.pubkey && *id == channel_id
            )
        })
        .await;

    payer.wait_until_payment_finished(payment_hash).await;

    let session = payer.get_payment_session(payment_hash).unwrap();
    assert!(
        session
            .attempts()
            .any(|attempt| attempt.is_success() && attempt.tried_times >= 2),
        "the first route omits the open fee, and the retry that pays it succeeds"
    );
    assert!(session.fee_paid() >= open_fee);
    assert!(session.fee_paid() <= 10_000);
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);
}

#[tokio::test]
async fn test_jit_payment_completes_after_lsp_restart() {
    init_tracing();

    let (payer, mut lsp, mut receiver) = start_jit_payment_nodes().await;
    let amount = 1000;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    let payment_hash = res.payment_hash;

    let channel_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    assert!(
        jit_tracking_has_payment(&lsp, payment_hash),
        "the pending open is stored before the channel is ready"
    );
    wait_until_jit_open_survives_disconnect(&lsp, receiver.pubkey, channel_id).await;

    lsp.restart().await;
    assert!(
        jit_tracking_has_payment(&lsp, payment_hash),
        "restart reloads the pending open and its reservation"
    );
    reconnect_receiver_to_lsp(&mut receiver, &mut lsp).await;
    wait_channel_ready(&receiver, channel_id).await;
    payer.wait_until_success(payment_hash).await;

    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);
    assert_eq!(channel_ids_with_peer(&lsp, receiver.pubkey).len(), 1);
}

fn lsp_jit_channel_state(
    lsp: &NetworkNode,
    receiver: crate::fiber::types::Pubkey,
    channel_id: Hash256,
) -> Option<ChannelState> {
    if let Some(state) = lsp.get_channel_actor_state_unchecked(channel_id) {
        return Some(state.state);
    }
    channel_ids_with_peer(lsp, receiver)
        .into_iter()
        .find_map(|id| {
            lsp.get_channel_actor_state_unchecked(id)
                .map(|state| state.state)
        })
}

async fn wait_until_jit_open_survives_disconnect(
    lsp: &NetworkNode,
    receiver: crate::fiber::types::Pubkey,
    channel_id: Hash256,
) {
    for _ in 0..100 {
        if lsp_jit_channel_state(lsp, receiver, channel_id)
            .is_some_and(|state| !state.can_abort_funding())
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "JIT channel {channel_id:?} stayed abortable in {:?}",
        lsp_jit_channel_state(lsp, receiver, channel_id)
    );
}

async fn reconnect_receiver_to_lsp(receiver: &mut NetworkNode, lsp: &mut NetworkNode) {
    let lsp_pubkey = lsp.pubkey;
    wait_for_peer_disconnect(receiver, lsp_pubkey).await;
    drain_pending_events(lsp).await;
    for _ in 0..4 {
        receiver.connect_to_nonblocking(lsp).await;
        let connected = event_matches(
            receiver,
            Duration::from_secs(3),
            |event| matches!(event, NetworkServiceEvent::PeerConnected(id, _) if id == &lsp_pubkey),
        )
        .await;
        if !connected {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        let receiver_ready = event_matches(receiver, Duration::from_secs(3), |event| {
            matches!(event, NetworkServiceEvent::DebugEvent(DebugEvent::Common(msg)) if msg == "PeerInit")
        })
        .await;
        if receiver_ready && lsp_channel_is_reachable(lsp, receiver.pubkey).await {
            return;
        }
    }
    panic!("receiver did not reconnect to the restarted LSP");
}

async fn lsp_channel_is_reachable(
    lsp: &NetworkNode,
    receiver: crate::fiber::types::Pubkey,
) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let reachable = channel_ids_with_peer(lsp, receiver)
            .into_iter()
            .any(|channel_id| {
                lsp.get_channel_actor_state_unchecked(channel_id)
                    .is_some_and(|state| {
                        state.connectivity_state != fiber_types::ChannelConnectivityState::Offline
                    })
            });
        if reachable {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

async fn drain_pending_events(node: &mut NetworkNode) {
    while next_event(node, Duration::from_millis(20)).await.is_some() {}
}

async fn wait_for_peer_disconnect(node: &mut NetworkNode, peer: crate::fiber::types::Pubkey) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = next_event(node, remaining).await else {
            return;
        };
        if matches!(event, NetworkServiceEvent::PeerDisConnected(id, _) if id == peer) {
            return;
        }
    }
}

async fn event_matches<F>(node: &mut NetworkNode, wait: Duration, mut matches_event: F) -> bool
where
    F: FnMut(&NetworkServiceEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + wait;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = next_event(node, remaining).await else {
            return false;
        };
        if matches_event(&event) {
            return true;
        }
    }
    false
}

async fn next_event(node: &mut NetworkNode, wait: Duration) -> Option<NetworkServiceEvent> {
    match tokio::time::timeout(wait, node.event_emitter.recv()).await {
        Ok(Some(event)) => Some(event),
        _ => None,
    }
}

async fn wait_channel_ready(node: &NetworkNode, channel_id: Hash256) {
    for _ in 0..50 {
        if node.get_channel_actor_state(channel_id).state == ChannelState::ChannelReady {
            return;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
    }
    panic!(
        "channel {channel_id:?} did not become ready, state {:?}",
        node.get_channel_actor_state(channel_id).state
    );
}

fn jit_tracking_has_payment(node: &NetworkNode, payment_hash: Hash256) -> bool {
    node.store.get_jit_tracking().is_some_and(|saved| {
        saved
            .opens
            .iter()
            .any(|open| open.payment_hash == payment_hash)
            || saved
                .reserved
                .iter()
                .any(|reservation| reservation.payment_hash == payment_hash)
    })
}

#[tokio::test]
async fn test_jit_second_payment_reuses_existing_channel() {
    init_tracing();

    let (payer, lsp, mut receiver) = start_jit_payment_nodes().await;
    let amount = 1000;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    receiver
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelReady(pubkey, _, _) if *pubkey == lsp.pubkey)
        })
        .await;
    payer.wait_until_success(res.payment_hash).await;
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);

    let spend = receiver
        .send_payment_keysend(&lsp, 500, false)
        .await
        .expect("spend received balance");
    receiver.wait_until_success(spend.payment_hash).await;
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);
}

#[tokio::test]
async fn test_jit_unregistered_peer_does_not_open_channel() {
    init_tracing();

    let mut lsp = start_jit_lsp().await;
    let mut payer = NetworkNode::new_with_node_name("jit-payer").await;
    let mut receiver = NetworkNode::new_with_node_name("jit-unregistered").await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;
    receiver.connect_to(&mut lsp).await;

    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(preimage)
        .payee_pub_key(receiver.pubkey.into())
        .trampoline_route_hint(lsp.pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &receiver.private_key.0))
        .expect("build invoice");
    receiver.insert_invoice(invoice.clone(), Some(preimage));

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_failed(res.payment_hash).await;
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
    assert!(channel_ids_with_peer(&lsp, receiver.pubkey).is_empty());
}

#[tokio::test]
async fn test_jit_insufficient_open_fee_does_not_open_channel() {
    init_tracing();

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-lsp".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.open_fee = Some(10_000);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-payer").await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, 1000).await;
    let err = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(1_000),
            ..Default::default()
        })
        .await
        .expect_err("fee below the invoice quote");
    assert!(
        err.contains("JIT open fee"),
        "unexpected payment error: {err}"
    );
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
    assert!(channel_ids_with_peer(&lsp, receiver.pubkey).is_empty());
}

#[tokio::test]
async fn test_jit_zero_max_funding_does_not_open_channel() {
    init_tracing();

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-lsp-uncapped".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-payer").await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    lsp.expect_debug_event("JitChannelRegisterRejected").await;

    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000))
        .payment_hash(payment_hash)
        .payee_pub_key(receiver.pubkey.into())
        .trampoline_route_hint(lsp.pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &receiver.private_key.0))
        .expect("build invoice");
    use crate::invoice::InvoiceStore;
    receiver
        .store
        .insert_invoice(invoice.clone(), Some(preimage))
        .expect("store invoice");
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_failed(res.payment_hash).await;
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
    assert!(channel_ids_with_peer(&lsp, receiver.pubkey).is_empty());
}

#[tokio::test]
async fn test_jit_second_inbound_payment_opens_another_channel() {
    init_tracing();

    let (payer, lsp, mut receiver) = start_jit_payment_nodes().await;
    let amount = 1000;
    let first = new_receiver_jit_invoice(&receiver, amount).await;
    let first_payment = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(first.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("first payment");
    receiver
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelReady(pubkey, _, _) if *pubkey == lsp.pubkey)
        })
        .await;
    payer.wait_until_success(first_payment.payment_hash).await;
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);

    let second = new_receiver_jit_invoice(&receiver, amount).await;
    let second_payment = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(second.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("second payment");
    payer.wait_until_success(second_payment.payment_hash).await;
    let channel_ids = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channel_ids.len(), 2);
    let received = wait_for_total_local_balance(&receiver, &channel_ids, amount * 2).await;
    assert_eq!(received, amount * 2);
}

#[tokio::test]
async fn test_jit_payment_above_receiver_max_does_not_open_channel() {
    init_tracing();

    let mut lsp = start_jit_lsp().await;
    let mut payer = NetworkNode::new_with_node_name("jit-payer").await;
    let mut receiver = start_jit_receiver_with_cap(lsp.pubkey, Some(100)).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000))
        .payment_hash(payment_hash)
        .payee_pub_key(receiver.pubkey.into())
        .trampoline_route_hint(lsp.pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &receiver.private_key.0))
        .expect("build over-cap invoice");
    use crate::invoice::InvoiceStore;
    receiver
        .store
        .insert_invoice(invoice.clone(), Some(preimage))
        .expect("store over-cap invoice");
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_failed(res.payment_hash).await;
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
    assert!(channel_ids_with_peer(&lsp, receiver.pubkey).is_empty());
}

async fn start_udt_jit_lsp() -> NetworkNode {
    NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                // Token units, not shannons. No CKB max_funding, so the CKB fee stays unset.
                config.jit.udts = vec![jit_udt_cfg(
                    "JIT UDT A",
                    None,
                    Some(HUGE_CKB_AMOUNT),
                    Some(u64::MAX),
                    None,
                )];
            })
            .build(),
    )
    .await
}

async fn start_udt_jit_receiver(lsp_pubkey: crate::fiber::types::Pubkey) -> NetworkNode {
    let hex_pk = hex::encode(lsp_pubkey.serialize());
    NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-receiver".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk.clone());
                config.jit.udts = vec![jit_udt_cfg("JIT UDT A", None, None, None, Some(u128::MAX))];
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await
}

async fn new_receiver_invoice(
    receiver: &NetworkNode,
    amount: u128,
    udt: Option<ckb_types::packed::Script>,
) -> CkbInvoice {
    let rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    let result = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount,
            description: Some("jit".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: udt.map(Into::into),
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await
        .expect("new invoice");
    result.invoice_address.parse().unwrap()
}

async fn start_udt_jit_payment_nodes() -> (NetworkNode, NetworkNode, NetworkNode) {
    let mut lsp = start_udt_jit_lsp().await;
    let mut payer = NetworkNode::new_with_node_name("jit-udt-payer").await;
    let mut receiver = start_udt_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            funding_udt_type_script: Some(jit_udt_script()),
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    (payer, lsp, receiver)
}

#[tokio::test]
async fn test_udt_jit_register_on_connect() {
    let mut lsp = start_udt_jit_lsp().await;
    let mut receiver = start_udt_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
}

#[tokio::test]
async fn test_udt_jit_invoice_quotes_liquidity_node_and_zero_fee() {
    let mut lsp = start_udt_jit_lsp().await;
    let mut receiver = start_udt_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_invoice(&receiver, 1000, Some(jit_udt_script())).await;
    assert_eq!(
        invoice.trampoline_route_hint().copied().map(Into::into),
        Some(lsp.pubkey)
    );
    assert_eq!(invoice.jit_open_fee(), None);
    assert!(invoice.allow_trampoline_routing());

    let ckb_invoice = new_receiver_invoice(&receiver, 1000, None).await;
    assert!(ckb_invoice.trampoline_route_hint().is_none());
    assert!(ckb_invoice.jit_open_fee().is_none());

    let other_invoice = new_receiver_invoice(&receiver, 1000, Some(other_udt_script())).await;
    assert!(other_invoice.trampoline_route_hint().is_none());
    assert!(other_invoice.jit_open_fee().is_none());

    let mut ckb_lsp = start_jit_lsp().await;
    let mut ckb_receiver = start_jit_receiver(ckb_lsp.pubkey).await;
    ckb_receiver.connect_to(&mut ckb_lsp).await;
    wait_jit_registration(&mut ckb_receiver, &mut ckb_lsp).await;
    let udt_on_ckb = new_receiver_invoice(&ckb_receiver, 1000, Some(jit_udt_script())).await;
    assert!(udt_on_ckb.trampoline_route_hint().is_none());
    assert!(udt_on_ckb.jit_open_fee().is_none());
}

#[tokio::test]
async fn test_udt_jit_payment_opens_private_channel_and_pays_the_token_amount() {
    init_tracing();

    let (payer, mut lsp, mut receiver) = start_udt_jit_payment_nodes().await;
    let amount = 1000;
    let invoice = new_receiver_invoice(&receiver, amount, Some(jit_udt_script())).await;
    assert_eq!(invoice.jit_open_fee(), None);

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    let payment_hash = res.payment_hash;

    let channel_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelReady(pubkey, id, _)
                    if *pubkey == lsp.pubkey && *id == channel_id
            )
        })
        .await;
    lsp.expect_event(|event| {
        matches!(
            event,
            NetworkServiceEvent::ChannelReady(pubkey, id, _)
                if *pubkey == receiver.pubkey && *id == channel_id
        )
    })
    .await;

    payer.wait_until_success(payment_hash).await;

    let receiver_state = receiver.get_channel_actor_state(channel_id);
    assert_eq!(receiver_state.state, ChannelState::ChannelReady);
    assert!(!receiver_state.is_public());
    assert!(!receiver_state.is_one_way);
    assert_eq!(
        receiver_state.funding_udt_type_script.as_ref(),
        Some(&jit_udt_script())
    );
    assert!(receiver_state.local_reserved_ckb_amount > 0);
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);
}

#[tokio::test]
async fn test_udt_jit_second_payment_opens_another_channel_without_a_token_cushion() {
    init_tracing();

    let (payer, lsp, mut receiver) = start_udt_jit_payment_nodes().await;
    let amount = 1000;
    let first = new_receiver_invoice(&receiver, amount, Some(jit_udt_script())).await;
    let first_payment = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(first.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("first payment");
    receiver
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelReady(pubkey, _, _) if *pubkey == lsp.pubkey)
        })
        .await;
    payer.wait_until_success(first_payment.payment_hash).await;
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);

    let second = new_receiver_invoice(&receiver, amount, Some(jit_udt_script())).await;
    let second_payment = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(second.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("second payment");
    payer.wait_until_success(second_payment.payment_hash).await;

    let channel_ids = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channel_ids.len(), 2);
    let received = wait_for_total_local_balance(&receiver, &channel_ids, amount * 2).await;
    assert_eq!(received, amount * 2);
    let lsp_left = wait_for_total_local_balance(&lsp, &channel_ids, 0).await;
    assert_eq!(lsp_left, 0);
}

#[tokio::test]
async fn test_ckb_jit_registration_does_not_accept_udt_open() {
    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let _ = new_receiver_jit_invoice(&receiver, 10_000_000_000).await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: 1_000,
                funding_udt_type_script: Some(jit_udt_script()),
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel");

    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _)
                    if *pubkey == lsp.pubkey
            )
        })
        .await;
    receiver.expect_debug_event("ChannelAutoAcceptFailed").await;
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
}

#[tokio::test]
async fn test_udt_jit_existing_channel_forwards_with_routing_fee_without_opening_second_channel() {
    init_tracing();

    let (payer, mut lsp, mut receiver) = start_udt_jit_payment_nodes().await;
    // Open an existing private UDT channel between LSP and receiver with default fee rate (1000 ppm).
    // Receiver is already JIT-registered and auto-accepts this private UDT open.
    let amount = 10_000;
    let invoice = new_receiver_invoice(&receiver, amount, Some(jit_udt_script())).await;
    assert_eq!(invoice.jit_open_fee(), None);
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: HUGE_CKB_AMOUNT,
                funding_udt_type_script: Some(jit_udt_script()),
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel");
    let channel_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelReady(pubkey, id, _)
                    if *pubkey == lsp.pubkey && *id == channel_id
            )
        })
        .await;
    lsp.expect_event(|event| {
        matches!(
            event,
            NetworkServiceEvent::ChannelReady(pubkey, id, _)
                if *pubkey == receiver.pubkey && *id == channel_id
        )
    })
    .await;
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_payment_finished(res.payment_hash).await;

    let session = payer.get_payment_session(res.payment_hash).unwrap();
    assert!(
        session.attempts().any(|attempt| attempt.is_success()),
        "zero-fee JIT invoice omits JitOpenFee and routes with standard trampoline fee"
    );
    let channel_ids = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channel_ids.len(), 1);
    assert_eq!(channel_ids[0], channel_id);
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
}

#[tokio::test]
async fn test_udt_jit_registration_rejects_ckb_mismatch_unwhitelisted_and_unfundable() {
    init_tracing();

    // 1. UDT-only LSP rejects a CKB receiver registration.
    let mut udt_lsp = start_udt_jit_lsp().await;
    let mut ckb_receiver = start_jit_receiver(udt_lsp.pubkey).await;
    ckb_receiver.connect_to(&mut udt_lsp).await;
    ckb_receiver
        .expect_debug_event("JitChannelRegisterSent")
        .await;
    udt_lsp
        .expect_debug_event("JitChannelRegisterRejected")
        .await;

    // 2. UDT LSP rejects a receiver registering a different UDT script.
    let lsp_hex = hex::encode(udt_lsp.pubkey.serialize());
    let mut other_receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-other-receiver".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(lsp_hex.clone());
                config.jit.udts = vec![jit_udt_cfg("JIT UDT B", None, None, None, Some(u128::MAX))];
            })
            .build(),
    )
    .await;
    other_receiver.connect_to(&mut udt_lsp).await;
    other_receiver
        .expect_debug_event("JitChannelRegisterSent")
        .await;
    udt_lsp
        .expect_debug_event("JitChannelRegisterRejected")
        .await;

    // 3. UDT LSP with max_funding = 0 rejects UDT registration.
    let mut zero_cap_lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-zero-cap-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.udts = vec![jit_udt_cfg(
                    "JIT UDT A",
                    None,
                    Some(0),
                    Some(u64::MAX),
                    None,
                )];
            })
            .build(),
    )
    .await;
    let mut receiver1 = start_udt_jit_receiver(zero_cap_lsp.pubkey).await;
    receiver1.connect_to(&mut zero_cap_lsp).await;
    receiver1.expect_debug_event("JitChannelRegisterSent").await;
    zero_cap_lsp
        .expect_debug_event("JitChannelRegisterRejected")
        .await;

    // 4. UDT LSP with ckb_capacity below reserved_capacity rejects UDT registration.
    let mut low_ckb_lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-low-ckb-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.udts = vec![jit_udt_cfg(
                    "JIT UDT A",
                    None,
                    Some(HUGE_CKB_AMOUNT),
                    Some(1),
                    None,
                )];
            })
            .build(),
    )
    .await;
    let mut receiver2 = start_udt_jit_receiver(low_ckb_lsp.pubkey).await;
    receiver2.connect_to(&mut low_ckb_lsp).await;
    receiver2.expect_debug_event("JitChannelRegisterSent").await;
    low_ckb_lsp
        .expect_debug_event("JitChannelRegisterRejected")
        .await;

    // 5. Unwhitelisted UDT entry on receiver is skipped when sending JitChannelRegister.
    let lsp_hex = hex::encode(udt_lsp.pubkey.serialize());
    let mut bad_receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-bad-script-receiver".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(lsp_hex.clone());
                config.jit.udts = vec![jit_udt_cfg(
                    "NOT IN WHITELIST",
                    None,
                    None,
                    None,
                    Some(u128::MAX),
                )];
            })
            .build(),
    )
    .await;
    bad_receiver.connect_to(&mut udt_lsp).await;
    let res = tokio::time::timeout(
        Duration::from_millis(300),
        bad_receiver.expect_debug_event("JitChannelRegisterSent"),
    )
    .await;
    assert!(
        res.is_err(),
        "unwhitelisted script must not send JitChannelRegister"
    );
}

#[tokio::test]
async fn test_udt_jit_min_and_max_funding_limits_refuse_open() {
    init_tracing();

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-bounded-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.udts = vec![jit_udt_cfg(
                    "JIT UDT A",
                    Some(500),
                    Some(2_000),
                    Some(u64::MAX),
                    None,
                )];
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-udt-bounded-payer").await;
    let mut receiver = start_udt_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            funding_udt_type_script: Some(jit_udt_script()),
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let receiver_rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    assert!(
        receiver_rpc
            .public_handler()
            .new_invoice(NewInvoiceParams {
                amount: 499,
                description: Some("too small".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: Some(gen_rand_sha256_hash().into()),
                payment_hash: None,
                expiry: None,
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: Some(jit_udt_script().into()),
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: None,
            })
            .await
            .is_err(),
        "receiver RPC must reject UDT JIT invoice below lsp min_amount"
    );
    // Also verify the LSP independently rejects a hand-crafted under-minimum invoice.
    let too_small = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(499))
        .udt_type_script(jit_udt_script())
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(receiver.pubkey.into())
        .trampoline_route_hint(lsp.pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &receiver.private_key.0))
        .expect("build hand-crafted small udt invoice");
    let small_res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(too_small.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send small payment");
    payer.wait_until_failed(small_res.payment_hash).await;
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());

    let too_large = new_receiver_invoice(&receiver, 2_001, Some(jit_udt_script())).await;
    let large_res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(too_large.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send large payment");
    payer.wait_until_failed(large_res.payment_hash).await;
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
}

#[tokio::test]
async fn test_dual_asset_lsp_isolates_ckb_settings_and_tlc_min_value_from_udt_jit() {
    init_tracing();

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-dual-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.open_fee = Some(2_500);
                config.jit.min_amount = Some(100_000_000);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.inbound_cushion = Some(50_000_000);
                config.tlc_min_value = Some(100_000_000);
                config.jit.udts = vec![jit_udt_cfg(
                    "JIT UDT A",
                    None,
                    Some(HUGE_CKB_AMOUNT),
                    Some(u64::MAX),
                    None,
                )];
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-dual-payer").await;
    let mut receiver = start_udt_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            funding_udt_type_script: Some(jit_udt_script()),
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let amount = 1_000;
    let invoice = new_receiver_invoice(&receiver, amount, Some(jit_udt_script())).await;
    assert_eq!(invoice.jit_open_fee(), None);

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_payment_finished(res.payment_hash).await;

    let channel_ids = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channel_ids.len(), 1);
    assert_eq!(
        wait_for_local_balance(&receiver, channel_ids[0], amount).await,
        amount
    );
    assert_eq!(wait_for_local_balance(&lsp, channel_ids[0], 0).await, 0);
    assert_eq!(
        lsp.get_channel_actor_state(channel_ids[0])
            .local_tlc_info
            .tlc_minimum_value,
        0,
        "a UDT JIT channel does not inherit the node's CKB TLC minimum"
    );
}

#[derive(Clone, Debug)]
struct ZeroBalanceWalletMiddleware {
    fund_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl ZeroBalanceWalletMiddleware {
    fn new() -> (Self, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let fund_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Self {
                fund_calls: fund_calls.clone(),
            },
            fund_calls,
        )
    }
}

#[async_trait::async_trait]
impl crate::ckb::tests::test_utils::MockChainActorMiddleware for ZeroBalanceWalletMiddleware {
    async fn handle(
        &mut self,
        _inner_self: ractor::ActorRef<crate::ckb::CkbChainMessage>,
        message: crate::ckb::CkbChainMessage,
        _state: &mut crate::ckb::tests::test_utils::MockChainActorState,
    ) -> Result<Option<crate::ckb::CkbChainMessage>, ractor::ActorProcessingErr> {
        match message {
            crate::ckb::CkbChainMessage::Fund(_tx, _request, reply) => {
                self.fund_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = reply.send(Err(crate::ckb::FundingError::DeadCell));
                return Ok(None);
            }
            crate::ckb::CkbChainMessage::GetSpendableCkbBalance { reply, .. } => {
                let _ = reply.send(Ok(0));
                return Ok(None);
            }
            _ => {}
        }
        Ok(Some(message))
    }

    fn clone_box(&self) -> Box<dyn crate::ckb::tests::test_utils::MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}

#[test]
fn test_jit_config_sponsor_receiver_reserve_default_and_yaml() {
    let default_cfg = FiberConfig::default();
    assert!(!default_cfg.jit_sponsor_receiver_reserve());
    assert!(!default_cfg.jit_channel_config().sponsor_receiver_reserve);

    let yaml = "jit:\n  service_enabled: true\n  sponsor_receiver_reserve: true\n";
    let opt: <FiberConfig as ClapSerde>::Opt = serde_yaml::from_str(yaml).expect("parse yaml");
    let parsed = FiberConfig::from(opt);
    assert!(parsed.jit_sponsor_receiver_reserve());
    assert!(parsed.jit_channel_config().sponsor_receiver_reserve);
}

#[tokio::test]
async fn test_jit_zero_ckb_receiver_succeeds_when_lsp_sponsors_reserve() {
    init_tracing();

    // Baseline: with jit_sponsor_receiver_reserve = false (default), a 0-CKB receiver cannot fund its reserve.
    {
        let mut lsp = start_jit_lsp().await;
        let mut payer = NetworkNode::new_with_node_name("jit-unsponsored-payer").await;
        let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
        let hex_pk = hex::encode(lsp.pubkey.serialize());
        let mut receiver = NetworkNode::new_with_config(
            NetworkNodeConfigBuilder::new()
                .node_name(Some("jit-unsponsored-zero-receiver".to_string()))
                .mock_chain_actor_middleware(Box::new(middleware))
                .fiber_config_updater(move |config| {
                    config.jit.lsp_pubkey = Some(hex_pk);
                    config.jit.max_amount = Some(u128::MAX);
                    config.jit.max_open_fee = Some(u64::MAX as u128);
                })
                .build(),
        )
        .await;

        payer.connect_to(&mut lsp).await;
        establish_channel_between_nodes(
            &mut payer,
            &mut lsp,
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        )
        .await;
        wait_for_network_graph_update(&payer, 1).await;
        wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

        receiver.connect_to(&mut lsp).await;
        wait_jit_registration(&mut receiver, &mut lsp).await;

        let invoice = new_receiver_jit_invoice(&receiver, 1_000).await;
        let res = payer
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                max_fee_amount: Some(10_000),
                ..Default::default()
            })
            .await
            .expect("send payment");
        payer.wait_until_failed(res.payment_hash).await;
        assert!(
            fund_calls.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "without sponsoring, receiver attempted to fund its own reserve and hit 0 balance"
        );
    }

    // Sponsored: with jit_sponsor_receiver_reserve = true, the LSP funds both reserves and payment succeeds.
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-sponsored-lsp".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(0);
                config.jit.sponsor_receiver_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-sponsored-payer").await;
    let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-sponsored-zero-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let amount = 1_000;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_success(res.payment_hash).await;

    let channel_ids = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channel_ids.len(), 1);
    let channel_id = channel_ids[0];
    let receiver_state = receiver.get_channel_actor_state(channel_id);
    assert_eq!(receiver_state.state, ChannelState::ChannelReady);
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
    assert_eq!(
        fund_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "0-CKB receiver must not attempt local funding when LSP sponsors its reserve"
    );

    use ckb_types::prelude::Unpack;
    let lsp_state = lsp.get_channel_actor_state(channel_id);
    let funding_tx = lsp_state.funding_tx.as_ref().expect("funding tx recorded");
    let cell_capacity: u64 = funding_tx
        .raw()
        .outputs()
        .get(0)
        .expect("funding cell output")
        .capacity()
        .unpack();
    assert_eq!(
        cell_capacity as u128,
        lsp_state.to_local_amount
            + lsp_state.to_remote_amount
            + lsp_state.local_reserved_ckb_amount as u128
            + lsp_state.remote_reserved_ckb_amount as u128
    );
}

#[tokio::test]
async fn test_jit_sponsor_receiver_reserve_enforces_max_funding_budget() {
    init_tracing();

    let reserved =
        crate::fiber::channel::reserved_capacity(&ckb_types::packed::Script::default(), &None)
            .expect("default reserve")
            .as_u64() as u128;
    // Allow local funding (reserved + payment_amount) <= max_funding,
    // while local + remote_reserved exceeds max_funding.
    let payment_amount = MIN_RESERVED_CKB;
    let max_funding = reserved + payment_amount + reserved - 1;

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-budget-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(max_funding);
                config.jit.open_fee = Some(0);
                config.jit.sponsor_receiver_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-budget-payer").await;
    let (middleware, _) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-budget-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, payment_amount).await;
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(50_000_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_failed(res.payment_hash).await;
    let session = payer
        .get_payment_session(res.payment_hash)
        .expect("failed payment session");
    let last_error = session.last_error.as_deref().unwrap_or_default();
    assert!(
        !last_error.contains("max_fee_amount"),
        "expected LSP max_funding rejection rather than fee cap error, got: {last_error}"
    );
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
    assert!(channel_ids_with_peer(&lsp, receiver.pubkey).is_empty());
}

struct DummyChannelProbe;

#[async_trait::async_trait]
impl ractor::Actor for DummyChannelProbe {
    type Msg = crate::fiber::channel::ChannelActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ractor::ActorRef<Self::Msg>,
        _args: Self::Arguments,
    ) -> Result<Self::State, ractor::ActorProcessingErr> {
        Ok(())
    }
}

#[tokio::test]
async fn test_jit_sponsor_receiver_reserve_rejects_oversized_shutdown_script() {
    init_tracing();

    let lsp = start_jit_lsp().await;
    let peer_sk = Privkey::from_slice(&[0x42; 32]);
    let peer_pubkey: crate::fiber::types::Pubkey = peer_sk.pubkey();
    let (id_tx, _id_rx) = tokio::sync::oneshot::channel();
    let local_reserved =
        crate::fiber::channel::reserved_capacity(&ckb_types::packed::Script::default(), &None)
            .expect("default reserve")
            .as_u64();

    let channel_actor = crate::fiber::channel::ChannelActor::new(
        lsp.pubkey,
        peer_pubkey,
        FiberActorRef::from_network(&lsp.network_actor),
        lsp.store.clone(),
        None,
    );
    let (myself, _myself_task) = ractor::Actor::spawn(None, DummyChannelProbe, ())
        .await
        .expect("spawn dummy probe");

    let channel_signer = crate::fiber::channel_signer::ChannelSigner::local(
        fiber_types::InMemorySigner::generate_from_seed(&[0x11; 32]),
    );
    let mut state = ractor::Actor::pre_start(
        &channel_actor,
        myself.clone(),
        crate::fiber::channel::ChannelInitializationParameter {
            operation: crate::fiber::channel::ChannelInitializationOperation::OpenChannel(
                crate::fiber::channel::OpenChannelParameter {
                    funding_amount: local_reserved as u128 + 10_000_000_000,
                    channel_signer,
                    tlc_info: fiber_types::ChannelTlcInfo::new(
                        0,
                        crate::fiber::config::MIN_TLC_EXPIRY_DELTA,
                        0,
                        crate::now_timestamp_as_millis_u64(),
                    ),
                    public_channel_info: None,
                    is_one_way: false,
                    funding_udt_type_script: None,
                    shutdown_script: ckb_types::packed::Script::default(),
                    channel_id_sender: id_tx,
                    commitment_fee_rate: None,
                    commitment_delay_epoch: None,
                    funding_fee_rate: None,
                    max_tlc_value_in_flight: crate::fiber::channel::DEFAULT_MAX_TLC_VALUE_IN_FLIGHT,
                    max_tlc_number_in_flight: crate::fiber::channel::MAX_TLC_NUMBER_IN_FLIGHT,
                },
            ),
            ephemeral_config: crate::fiber::channel::ChannelEphemeralConfig {
                sponsor_remote_reserve_max_ckb: Some(local_reserved),
                ..Default::default()
            },
            private_key: lsp.private_key.clone(),
        },
    )
    .await
    .expect("initialize channel actor");

    let peer_signer = fiber_types::InMemorySigner::generate_from_seed(&[0x55; 32]);
    let peer_pubkeys = peer_signer.get_base_public_keys();
    let peer_nonce = musig2::SecNonce::build([0x77; 32]).build().public_nonce();
    let oversized_shutdown_script = ckb_types::packed::Script::new_builder()
        .args([0xaa_u8; 200].pack())
        .build();
    let oversized_reserve =
        crate::fiber::channel::reserved_capacity(&oversized_shutdown_script, &None)
            .expect("oversized reserve")
            .as_u64();
    assert!(oversized_reserve > local_reserved);

    let accept = crate::fiber::types::AcceptChannelV2 {
        channel_id: state.get_id(),
        funding_amount: 0,
        shutdown_script: oversized_shutdown_script,
        reserved_ckb_amount: oversized_reserve,
        max_tlc_value_in_flight: u128::MAX,
        max_tlc_number_in_flight: 10,
        funding_pubkey: peer_pubkeys.funding_pubkey,
        tlc_basepoint: peer_pubkeys.tlc_base_key,
        first_per_commitment_point: peer_signer.get_commitment_point(1),
        second_per_commitment_point: peer_signer.get_commitment_point(2),
        initial_commitment_nonce: peer_nonce,
        channel_features: 1,
        channel_announcement_nonce: None,
    };
    let err = channel_actor
        .handle_peer_message(
            &myself,
            &mut state,
            crate::fiber::types::FiberChannelMessage::AcceptChannelV2(accept),
        )
        .await
        .expect_err("oversized shutdown_script must be rejected by sponsor cap");
    assert!(
        err.to_string().contains("exceeds sponsored reserve cap"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn test_udt_jit_zero_ckb_receiver_succeeds_when_lsp_sponsors_reserve() {
    init_tracing();

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-sponsored-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.udts = vec![jit_udt_cfg(
                    "JIT UDT A",
                    None,
                    Some(HUGE_CKB_AMOUNT),
                    Some(u64::MAX),
                    None,
                )];
                config.jit.sponsor_receiver_reserve = Some(true);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-udt-sponsored-payer").await;
    let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-zero-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.udts = vec![jit_udt_cfg("JIT UDT A", None, None, None, Some(u128::MAX))];
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            funding_udt_type_script: Some(jit_udt_script()),
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let amount = 1_000;
    let invoice = new_receiver_invoice(&receiver, amount, Some(jit_udt_script())).await;
    assert_eq!(invoice.jit_open_fee(), None);

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_payment_finished(res.payment_hash).await;

    let channel_ids = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channel_ids.len(), 1);
    let channel_id = channel_ids[0];
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
    assert_eq!(wait_for_local_balance(&lsp, channel_id, 0).await, 0);
    assert_eq!(
        fund_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "0-CKB UDT receiver must not attempt local funding when LSP sponsors its reserve"
    );
}

#[test]
fn test_jit_config_mainnet_and_testnet_sponsor_requires_allowlist_and_budget() {
    let (_hex, valid_pk) = sample_pubkey_hex();
    let valid_pk_hex = hex::encode(valid_pk.serialize());

    for chain in ["mainnet", "testnet"] {
        let base = |allow: Option<Vec<String>>, cap: Option<u64>| FiberConfig {
            chain: chain.to_string(),
            jit: crate::fiber::config::JitConfig {
                sponsor_receiver_reserve: Some(true),
                sponsor_allowed_peers: allow,
                sponsor_max_total_ckb: cap,
                ..Default::default()
            },
            ..Default::default()
        };

        let err_no_allow = base(None, Some(100_000_000_000))
            .validate()
            .expect_err("sponsor without allowlist must fail");
        assert!(
            err_no_allow.contains("jit.sponsor_allowed_peers"),
            "unexpected error for {chain}: {err_no_allow}"
        );

        let err_empty_allow = base(Some(vec![]), Some(100_000_000_000))
            .validate()
            .expect_err("sponsor with empty allowlist must fail");
        assert!(
            err_empty_allow.contains("jit.sponsor_allowed_peers"),
            "unexpected error for {chain}: {err_empty_allow}"
        );

        let err_bad_pk = base(
            Some(vec!["not-a-pubkey".to_string()]),
            Some(100_000_000_000),
        )
        .validate()
        .expect_err("invalid pubkey in allowlist must fail");
        assert!(
            err_bad_pk.contains("fiber.jit.sponsor_allowed_peers"),
            "unexpected error for {chain}: {err_bad_pk}"
        );

        let err_no_cap = base(Some(vec![valid_pk_hex.clone()]), None)
            .validate()
            .expect_err("sponsor without cap must fail");
        assert!(
            err_no_cap.contains("jit.sponsor_max_total_ckb"),
            "unexpected error for {chain}: {err_no_cap}"
        );

        let err_zero_cap = base(Some(vec![valid_pk_hex.clone()]), Some(0))
            .validate()
            .expect_err("sponsor with zero cap must fail");
        assert!(
            err_zero_cap.contains("jit.sponsor_max_total_ckb"),
            "unexpected error for {chain}: {err_zero_cap}"
        );

        base(Some(vec![valid_pk_hex.clone()]), Some(100_000_000_000))
            .validate()
            .unwrap_or_else(|e| {
                panic!("{chain} sponsor with allowlist and positive cap should be valid: {e}")
            });
    }

    let devnet_open = FiberConfig {
        chain: "devnet".to_string(),
        jit: crate::fiber::config::JitConfig {
            sponsor_receiver_reserve: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    devnet_open
        .validate()
        .expect("devnet allows unset allowlist and global cap");
}

#[tokio::test]
async fn test_jit_sponsor_allowlist_one_time_per_peer_and_global_budget() {
    init_tracing();

    let lsp_dir = std::sync::Arc::new(crate::test_utils::TempDir::new("jit-sponsor-guards-lsp"));
    let lsp_pubkey =
        crate::test_utils::get_fiber_config(lsp_dir.as_ref(), Some("jit-guards-lsp")).public_key();
    let lsp_hex = hex::encode(lsp_pubkey.inner_ref());

    let reserved =
        crate::fiber::channel::reserved_capacity(&ckb_types::packed::Script::default(), &None)
            .expect("default reserve")
            .as_u64();

    let spawn_zero_receiver = |name: &'static str, max_amount: u128, lsp_pk: String| async move {
        let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
        let node = NetworkNode::new_with_config(
            NetworkNodeConfigBuilder::new()
                .node_name(Some(name.to_string()))
                .mock_chain_actor_middleware(Box::new(middleware))
                .fiber_config_updater(move |config| {
                    config.jit.lsp_pubkey = Some(lsp_pk);
                    config.jit.max_amount = Some(max_amount);
                    config.jit.max_open_fee = Some(u64::MAX as u128);
                })
                .build(),
        )
        .await;
        (node, fund_calls)
    };

    // receiver_allowed_1 & receiver_allowed_2 are in the allowlist; receiver_denied is not.
    // Max per-channel amount is 1_500 so a second 1_500 payment to receiver_allowed_1 requires a 2nd channel.
    let (mut receiver_1, _calls_1) =
        spawn_zero_receiver("jit-allow-1", 1_500, lsp_hex.clone()).await;
    let (mut receiver_2, _calls_2) =
        spawn_zero_receiver("jit-allow-2", 1_500, lsp_hex.clone()).await;
    let (mut receiver_denied, _calls_denied) =
        spawn_zero_receiver("jit-denied", 1_500, lsp_hex).await;

    let allowed = vec![
        hex::encode(receiver_1.pubkey.serialize()),
        hex::encode(receiver_2.pubkey.serialize()),
    ];
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .base_dir(lsp_dir)
            .node_name(Some("jit-guards-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(0);
                config.jit.sponsor_receiver_reserve = Some(true);
                config.jit.sponsor_allowed_peers = Some(allowed);
                config.jit.open_failure_cooldown_seconds = Some(0);
                // Budget enough for strictly ONE sponsored channel.
                config.jit.sponsor_max_total_ckb = Some(reserved);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-guards-payer").await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver_denied.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver_denied, &mut lsp).await;
    receiver_1.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver_1, &mut lsp).await;
    receiver_2.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver_2, &mut lsp).await;

    // 1. Non-allowlisted 0-CKB receiver is NOT sponsored and fails.
    let denied_invoice = new_receiver_jit_invoice(&receiver_denied, 1_000).await;
    let denied_res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(denied_invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send denied payment");
    payer.wait_until_failed(denied_res.payment_hash).await;
    assert!(channel_ids_with_peer(&receiver_denied, lsp.pubkey).is_empty());

    // 2. First allowlisted 0-CKB receiver IS sponsored and succeeds.
    let r1_inv1 = new_receiver_jit_invoice(&receiver_1, 1_000).await;
    let r1_res1 = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(r1_inv1.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send r1 first payment");
    payer.wait_until_success(r1_res1.payment_hash).await;
    assert_eq!(channel_ids_with_peer(&receiver_1, lsp.pubkey).len(), 1);

    // 3. A second channel for receiver_1 is NOT sponsored again (one-time per peer).
    let r1_inv2 = new_receiver_jit_invoice(&receiver_1, 1_000).await;
    let r1_res2 = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(r1_inv2.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send r1 second payment");
    payer.wait_until_failed(r1_res2.payment_hash).await;
    assert_eq!(channel_ids_with_peer(&receiver_1, lsp.pubkey).len(), 1);

    // 4. Second allowlisted 0-CKB receiver is blocked because the global sponsor budget is spent.
    let r2_inv = new_receiver_jit_invoice(&receiver_2, 1_000).await;
    let r2_res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(r2_inv.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send r2 payment");
    payer.wait_until_failed(r2_res.payment_hash).await;
    assert!(channel_ids_with_peer(&receiver_2, lsp.pubkey).is_empty());
}

#[tokio::test]
async fn test_udt_jit_registration_rejects_1x_ckb_capacity_when_sponsoring() {
    init_tracing();

    let udt_script = jit_udt_script();
    let one_x_reserved = crate::fiber::channel::reserved_capacity(
        &ckb_types::packed::Script::default(),
        &Some(udt_script),
    )
    .expect("udt reserved capacity")
    .as_u64();

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-udt-1x-cap-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                // Covers 1x reserve, but below 2x required when sponsoring.
                config.jit.udts = vec![jit_udt_cfg(
                    "JIT UDT A",
                    None,
                    Some(HUGE_CKB_AMOUNT),
                    Some(one_x_reserved),
                    None,
                )];
                config.jit.sponsor_receiver_reserve = Some(true);
            })
            .build(),
    )
    .await;
    let mut receiver = start_udt_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    receiver.expect_debug_event("JitChannelRegisterSent").await;
    lsp.expect_debug_event("JitChannelRegisterRejected").await;
}

#[tokio::test]
async fn test_jit_payment_success_releases_reservation_even_if_upstream_offline() {
    init_tracing();

    let (payer, lsp, receiver) = start_jit_payment_nodes().await;
    // Prevent upstream trampoline TLC removal from running after PaymentSucceeded;
    // PaymentSucceeded itself must still clear the downstream JIT reservation.
    call!(lsp.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::Test(
            crate::TestCommand::SetTrampolineSettlementPaused(true, reply),
        ))
    })
    .expect("pause upstream settlement");

    let amount = 1_000;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    // Downstream payment settles cleanly on LSP while upstream settlement remains paused.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let lsp_settled = lsp
                .store
                .get_payment_session(res.payment_hash)
                .is_some_and(|s| s.status == fiber_types::PaymentStatus::Success);
            let reserved_empty = lsp
                .store
                .get_jit_tracking()
                .is_none_or(|tracking| tracking.reserved.is_empty());
            let receiver_channels = channel_ids_with_peer(&receiver, lsp.pubkey);
            let receiver_credited = receiver_channels.len() == 1
                && receiver.get_local_balance_from_channel(receiver_channels[0]) == amount;
            if lsp_settled && reserved_empty && receiver_credited {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("JIT channel reservation should be cleared immediately on PaymentSucceeded");

    let channel_ids = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channel_ids.len(), 1);
    assert_eq!(
        receiver.get_local_balance_from_channel(channel_ids[0]),
        amount
    );
}

#[tokio::test]
async fn test_jit_open_failure_triggers_per_peer_cooldown_and_caps_timeout() {
    init_tracing();

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-cooldown-lsp".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(0);
                config.jit.open_failure_cooldown_seconds = Some(60);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;

    let mut payer = NetworkNode::new_with_node_name("jit-cooldown-payer").await;
    let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-cooldown-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    // First attempt opens and fails due to 0-CKB receiver, putting the peer in cooldown.
    let inv1 = new_receiver_jit_invoice(&receiver, 1_000).await;
    let res1 = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(inv1.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send first payment");
    payer.wait_until_failed(res1.payment_hash).await;
    let calls_after_first = fund_calls.load(std::sync::atomic::Ordering::SeqCst);
    assert!(calls_after_first > 0);

    // Second attempt immediately hits peer cooldown without opening another channel.
    let inv2 = new_receiver_jit_invoice(&receiver, 1_000).await;
    let res2 = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(inv2.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send second payment");
    payer.wait_until_failed(res2.payment_hash).await;
    assert_eq!(
        fund_calls.load(std::sync::atomic::Ordering::SeqCst),
        calls_after_first,
        "cooldown must stop repeated JIT channel opens to the failing peer"
    );
}

#[tokio::test]
async fn test_jit_receiver_aborts_cleanly_on_invalid_open_channel_params() {
    init_tracing();

    let mut lsp = start_jit_lsp().await;
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-invalid-accept-receiver".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
                // Larger than MIN_TLC_EXPIRY_DELTA (1.33s in debug) but smaller than
                // 2/3 * 80 epochs (~106.6s in debug) so create_inbound_channel fails validation.
                config.tlc_expiry_delta = Some(5_000);
            })
            .build(),
    )
    .await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let _ = new_receiver_jit_invoice(&receiver, 10_000_000_000).await;

    // Pass LSP validation (80 epochs, default 4h tlc_expiry_delta), while failing receiver's
    // check_tlc_delta_with_epochs inside create_inbound_channel.
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: MIN_RESERVED_CKB + 10_000_000_000,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: Some(ckb_types::core::EpochNumberWithFraction::new(
                    80, 0, 1,
                )),
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel command accepted");

    receiver.expect_debug_event("ChannelAutoAcceptFailed").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if channel_ids_with_peer(&lsp, receiver.pubkey).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("LSP should abort and clean up invalid channel open after TxAbort");
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
}

#[tokio::test]
async fn test_jit_restore_rehydrates_sponsor_cap_and_timeout() {
    init_tracing();

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-restore-sponsor-lsp".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(0);
                config.jit.sponsor_receiver_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-restore-sponsor-payer").await;
    let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-restore-sponsor-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let amount = 1_000;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    let payment_hash = res.payment_hash;

    let channel_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    wait_until_jit_open_survives_disconnect(&lsp, receiver.pubkey, channel_id).await;

    lsp.restart().await;
    reconnect_receiver_to_lsp(&mut receiver, &mut lsp).await;
    wait_channel_ready(&receiver, channel_id).await;
    payer.wait_until_success(payment_hash).await;

    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
    assert_eq!(fund_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_jit_two_hop_trampoline_retries_after_open_fee_refusal() {
    init_tracing();

    let open_fee = 2_500;
    let mut lsp = start_jit_lsp_with_fee(open_fee).await;
    let mut t1 = NetworkNode::new_with_node_name("jit-2hop-t1").await;
    let mut payer = NetworkNode::new_with_node_name("jit-2hop-payer").await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut t1).await;
    let (c_payer_t1, tx_payer_t1_hash) = establish_channel_between_nodes(
        &mut payer,
        &mut t1,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    let tx_payer_t1 = payer
        .get_transaction_view_from_hash(tx_payer_t1_hash)
        .await
        .expect("payer->t1 funding tx");
    lsp.submit_tx(tx_payer_t1).await;
    lsp.add_channel_tx(c_payer_t1, tx_payer_t1_hash);

    t1.connect_to(&mut lsp).await;
    let (c_t1_lsp, tx_t1_lsp_hash) = establish_channel_between_nodes(
        &mut t1,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    let tx_t1_lsp = t1
        .get_transaction_view_from_hash(tx_t1_lsp_hash)
        .await
        .expect("t1->lsp funding tx");
    payer.submit_tx(tx_t1_lsp).await;
    payer.add_channel_tx(c_t1_lsp, tx_t1_lsp_hash);

    wait_for_network_graph_update(&payer, 2).await;
    wait_for_network_graph_update(&t1, 2).await;
    wait_until_node_supports_trampoline_routing(&payer, &t1).await;
    wait_until_node_supports_trampoline_routing(&t1, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let amount = 1_000;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(invoice.jit_open_fee(), Some(open_fee));

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![t1.pubkey, lsp.pubkey]),
            max_fee_amount: Some(50_000),
            ..Default::default()
        })
        .await
        .expect("send 2-hop payment");
    payer.wait_until_payment_finished(res.payment_hash).await;

    let channel_ids = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channel_ids.len(), 1);
    assert_eq!(
        wait_for_local_balance(&receiver, channel_ids[0], amount).await,
        amount
    );
    let session = payer.get_payment_session(res.payment_hash).unwrap();
    assert!(
        session
            .attempts()
            .any(|attempt| attempt.is_success() && attempt.tried_times >= 2),
        "2-hop trampoline must retry with open_fee after FeeInsufficient"
    );
}

#[tokio::test]
async fn test_jit_existing_nonzero_fee_channel_exceeding_nonzero_open_fee_succeeds() {
    init_tracing();

    let open_fee = 1_000;
    let (payer, lsp, mut receiver) = start_jit_payment_nodes_with_fee(open_fee).await;
    let amount = 100_000_000u128;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(invoice.jit_open_fee(), Some(open_fee));

    // Existing private channel charges 1000 ppm: forwarding 100_000_000 requires 100_000 > open_fee (1_000).
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: HUGE_CKB_AMOUNT,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: Some(1_000),
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel");
    let channel_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    wait_channel_ready(&receiver, channel_id).await;
    wait_channel_ready(&lsp, channel_id).await;

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(500_000),
            max_fee_rate: Some(10),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_success(res.payment_hash).await;

    let channel_ids = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channel_ids, vec![channel_id]);
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
}

#[tokio::test]
async fn test_jit_sponsor_global_budget_persists_across_lsp_restart() {
    init_tracing();

    let lsp_dir = std::sync::Arc::new(crate::test_utils::TempDir::new(
        "jit-sponsor-restart-budget-lsp",
    ));
    let lsp_pubkey = crate::test_utils::get_fiber_config(
        lsp_dir.as_ref(),
        Some("jit-sponsor-restart-budget-lsp"),
    )
    .public_key();
    let lsp_hex = hex::encode(lsp_pubkey.inner_ref());

    let reserved =
        crate::fiber::channel::reserved_capacity(&ckb_types::packed::Script::default(), &None)
            .expect("default reserve")
            .as_u64();

    let spawn_zero_receiver = |name: &'static str, lsp_pk: String| async move {
        let (middleware, _calls) = ZeroBalanceWalletMiddleware::new();
        NetworkNode::new_with_config(
            NetworkNodeConfigBuilder::new()
                .node_name(Some(name.to_string()))
                .mock_chain_actor_middleware(Box::new(middleware))
                .fiber_config_updater(move |config| {
                    config.jit.lsp_pubkey = Some(lsp_pk);
                    config.jit.max_amount = Some(u128::MAX);
                    config.jit.max_open_fee = Some(u64::MAX as u128);
                })
                .build(),
        )
        .await
    };

    let mut receiver_1 = spawn_zero_receiver("jit-budget-r1", lsp_hex.clone()).await;
    let mut receiver_2 = spawn_zero_receiver("jit-budget-r2", lsp_hex).await;
    let allowed = vec![
        hex::encode(receiver_1.pubkey.serialize()),
        hex::encode(receiver_2.pubkey.serialize()),
    ];

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .base_dir(lsp_dir)
            .node_name(Some("jit-sponsor-restart-budget-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(0);
                config.jit.sponsor_receiver_reserve = Some(true);
                config.jit.sponsor_allowed_peers = Some(allowed);
                config.jit.sponsor_max_total_ckb = Some(reserved);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-budget-payer").await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver_1.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver_1, &mut lsp).await;

    let inv1 = new_receiver_jit_invoice(&receiver_1, 1_000).await;
    let res1 = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(inv1.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send r1 payment");
    payer.wait_until_success(res1.payment_hash).await;
    assert_eq!(channel_ids_with_peer(&receiver_1, lsp.pubkey).len(), 1);

    // Restart LSP: cumulative sponsored budget must remain exhausted.
    lsp.restart().await;
    if !lsp_channel_is_reachable(&lsp, payer.pubkey).await {
        payer.connect_to_nonblocking(&lsp).await;
        assert!(
            lsp_channel_is_reachable(&lsp, payer.pubkey).await,
            "payer channel should reestablish with restarted LSP"
        );
    }
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver_2.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver_2, &mut lsp).await;

    let inv2 = new_receiver_jit_invoice(&receiver_2, 1_000).await;
    let res2 = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(inv2.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send r2 payment");
    payer.wait_until_failed(res2.payment_hash).await;
    assert!(channel_ids_with_peer(&receiver_2, lsp.pubkey).is_empty());
}

#[tokio::test]
async fn test_jit_ckb_below_tlc_min_value_refuses_open() {
    init_tracing();

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-tlc-min-lsp".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(0);
                config.jit.min_amount = Some(0);
                config.tlc_min_value = Some(10_000);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-tlc-min-payer").await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let receiver_rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    assert!(
        receiver_rpc
            .public_handler()
            .new_invoice(NewInvoiceParams {
                amount: 1_000,
                description: Some("below tlc min".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: Some(gen_rand_sha256_hash().into()),
                payment_hash: None,
                expiry: None,
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: None,
            })
            .await
            .is_err(),
        "receiver RPC must reject CKB JIT invoice below LSP tlc_min_value"
    );
    // Also verify the LSP independently rejects a hand-crafted under-minimum invoice.
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(receiver.pubkey.into())
        .trampoline_route_hint(lsp.pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &receiver.private_key.0))
        .expect("build hand-crafted small ckb invoice");
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_failed(res.payment_hash).await;
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
}

#[tokio::test]
async fn test_jit_lsp_can_pay_own_receiver_invoice() {
    init_tracing();

    let open_fee = 2_500;
    let mut lsp = start_jit_lsp_with_fee(open_fee).await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    let amount = 10_000;
    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(invoice.jit_open_fee(), Some(open_fee));

    // Establish a direct channel from LSP to receiver.
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: HUGE_CKB_AMOUNT,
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
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, message)
        .expect("lsp alive")
        .expect("open channel");
    let channel_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    wait_channel_ready(&receiver, channel_id).await;
    wait_channel_ready(&lsp, channel_id).await;

    let res = lsp
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("LSP must be allowed to pay its own receiver JIT invoice directly");
    lsp.wait_until_success(res.payment_hash).await;
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount
    );
}

#[tokio::test]
async fn test_jit_receiver_without_max_amount_does_not_register_or_quote() {
    init_tracing();

    let mut lsp = start_jit_lsp().await;
    let mut receiver = start_jit_receiver_with_cap(lsp.pubkey, None).await;
    receiver.connect_to(&mut lsp).await;

    // Receiver with unset jit_max_amount must not send JitChannelRegister or quote JIT terms.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    let err = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: 1_000,
            description: Some("no-max".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await
        .expect_err("unregistered receiver must fail closed instead of quoting JIT terms");
    assert!(
        err.to_string()
            .contains("JIT liquidity node has not confirmed the open fee"),
        "unexpected invoice error: {err}"
    );

    // Even if a malicious/buggy peer sends max_amount = 0, LSP rejects it.
    receiver
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::SendFiberMessage(
                crate::fiber::network::FiberMessageWithTarget::new(
                    lsp.pubkey,
                    crate::fiber::types::FiberMessage::jit_channel_register(
                        crate::fiber::types::JitChannelRegister {
                            funding_udt_type_script: None,
                            max_amount: 0,
                            open_fee: 0,
                            min_amount: 0,
                            flags: 0,
                        },
                    ),
                ),
            ),
        ))
        .expect("send zero max_amount register");
    lsp.expect_debug_event("JitChannelRegisterRejected").await;
}

#[derive(Clone, Debug)]
struct HoldTxTracerMiddleware {
    hold: std::sync::Arc<std::sync::atomic::AtomicBool>,
    held: std::sync::Arc<std::sync::Mutex<Vec<crate::ckb::CkbTxTracer>>>,
}

impl HoldTxTracerMiddleware {
    fn new() -> (Self, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let hold = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        (
            Self {
                hold: hold.clone(),
                held: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            },
            hold,
        )
    }
}

#[async_trait::async_trait]
impl crate::ckb::tests::test_utils::MockChainActorMiddleware for HoldTxTracerMiddleware {
    async fn handle(
        &mut self,
        _inner_self: ractor::ActorRef<crate::ckb::CkbChainMessage>,
        message: crate::ckb::CkbChainMessage,
        _state: &mut crate::ckb::tests::test_utils::MockChainActorState,
    ) -> Result<Option<crate::ckb::CkbChainMessage>, ractor::ActorProcessingErr> {
        if self.hold.load(std::sync::atomic::Ordering::SeqCst) {
            if let crate::ckb::CkbChainMessage::CreateTxTracer(tracer) = message {
                self.held.lock().expect("held tracers lock").push(tracer);
                return Ok(None);
            }
        }
        Ok(Some(message))
    }

    fn clone_box(&self) -> Box<dyn crate::ckb::tests::test_utils::MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}

#[tokio::test]
async fn test_jit_queued_payment_drains_after_restart_when_orphan_open_becomes_ready() {
    init_tracing();

    let (hold_middleware, hold) = HoldTxTracerMiddleware::new();
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-orphan-drain-lsp".to_string()))
            .mock_chain_actor_middleware(Box::new(hold_middleware))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(0);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-orphan-drain-payer").await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    // Hold funding transaction tracer confirmations so C1 stops at AwaitingChannelReady
    // while P2 arrives and queues behind it.
    hold.store(true, std::sync::atomic::Ordering::SeqCst);

    let inv1 = new_receiver_jit_invoice(&receiver, 1_000).await;
    let res1 = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(inv1.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send P1");
    let p1_hash = res1.payment_hash;

    let c1 = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                lsp_jit_channel_state(&lsp, receiver.pubkey, c1),
                Some(ChannelState::AwaitingChannelReady(_))
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("C1 should reach AwaitingChannelReady while tracer is held");

    let inv2 = new_receiver_jit_invoice(&receiver, 1_000).await;
    let res2 = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(inv2.to_string()),
            max_fee_amount: Some(10_000),
            ..Default::default()
        })
        .await
        .expect("send P2");
    let p2_hash = res2.payment_hash;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let queued_behind_c1 = lsp.store.get_jit_tracking().is_some_and(|tracking| {
                tracking.opens.iter().any(|o| o.payment_hash == p1_hash)
                    && tracking
                        .queued
                        .iter()
                        .any(|q| q.payments.contains(&p2_hash))
            });
            if queued_behind_c1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("P2 should be queued behind C1");

    // Simulate P1 failing before restart so restore drops C1 from `opens` while
    // retaining P2 in `queued`.
    let mut p1_session = lsp.store.get_payment_session(p1_hash).expect("P1 session");
    p1_session.set_failed_status("upstream TLC removed");
    lsp.store.insert_payment_session(p1_session);

    hold.store(false, std::sync::atomic::Ordering::SeqCst);
    lsp.restart().await;

    let tracking = lsp
        .store
        .get_jit_tracking()
        .expect("jit tracking persisted");
    assert!(
        tracking.opens.is_empty(),
        "orphaned P1 open should be dropped on restore"
    );
    assert!(
        tracking
            .queued
            .iter()
            .any(|q| q.payments.contains(&p2_hash)),
        "P2 should remain queued after restart"
    );

    reconnect_receiver_to_lsp(&mut receiver, &mut lsp).await;
    if !lsp_channel_is_reachable(&lsp, payer.pubkey).await {
        payer.connect_to_nonblocking(&lsp).await;
        assert!(
            lsp_channel_is_reachable(&lsp, payer.pubkey).await,
            "payer channel should reestablish with restarted LSP"
        );
    }

    // When C1 becomes ready after restart, P2 must drain from `queued` and succeed.
    payer.wait_until_success(p2_hash).await;
    let channels = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(
        channels.len(),
        1,
        "P2 must reuse orphaned C1 instead of opening a second channel"
    );
    assert_eq!(
        wait_for_local_balance(&receiver, channels[0], 1_000).await,
        1_000
    );
}

#[derive(Clone, Debug)]
struct SendTxRecorderMiddleware {
    sent_tx_hashes: std::sync::Arc<std::sync::Mutex<Vec<Hash256>>>,
}

impl SendTxRecorderMiddleware {
    fn new() -> (Self, std::sync::Arc<std::sync::Mutex<Vec<Hash256>>>) {
        let sent_tx_hashes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                sent_tx_hashes: sent_tx_hashes.clone(),
            },
            sent_tx_hashes,
        )
    }
}

#[async_trait::async_trait]
impl crate::ckb::tests::test_utils::MockChainActorMiddleware for SendTxRecorderMiddleware {
    async fn handle(
        &mut self,
        _inner_self: ractor::ActorRef<crate::ckb::CkbChainMessage>,
        message: crate::ckb::CkbChainMessage,
        _state: &mut crate::ckb::tests::test_utils::MockChainActorState,
    ) -> Result<Option<crate::ckb::CkbChainMessage>, ractor::ActorProcessingErr> {
        if let crate::ckb::CkbChainMessage::SendTx(ref tx, _) = message {
            self.sent_tx_hashes
                .lock()
                .expect("sent_tx_hashes lock")
                .push(tx.hash().into());
        }
        Ok(Some(message))
    }

    fn clone_box(&self) -> Box<dyn crate::ckb::tests::test_utils::MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}

#[tokio::test]
async fn test_jit_self_funded_reserve_open_without_allowlist_and_exact_accounting() {
    init_tracing();

    let open_fee = 200_000_000u128; // 2 CKB
    let min_amount = 11_000_000_000u128; // 110 CKB
    let amount = 15_000_000_000u128; // 150 CKB
    let (tx_recorder, sent_txs) = SendTxRecorderMiddleware::new();
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-carve-out-lsp".to_string()))
            .mock_chain_actor_middleware(Box::new(tx_recorder))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    assert!(lsp.fiber_config.jit_sponsor_allowed_peers().is_none());

    let mut payer = NetworkNode::new_with_node_name("jit-carve-out-payer").await;
    let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-carve-out-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    let (payer_lsp_chan, _) = establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    let lsp_upstream_before = lsp.get_local_balance_from_channel(payer_lsp_chan);
    let sent_before = sent_txs.lock().expect("sent_txs lock").len();

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(invoice.jit_open_fee(), None);

    let max_fee = 20_000_000u128; // 0.2 CKB: satisfies trampoline min (0.15 CKB) while 10x below open_fee (2 CKB).
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(max_fee),
            ..Default::default()
        })
        .await
        .expect("send payment");
    let payment_hash = res.payment_hash;
    payer.wait_until_success(payment_hash).await;

    let channels = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channels.len(), 1);
    let channel_id = channels[0];

    let receiver_state = receiver.get_channel_actor_state(channel_id);
    let lsp_state = lsp.get_channel_actor_state(channel_id);
    let reserve = u128::from(receiver_state.local_reserved_ckb_amount);
    assert!(reserve > 0);
    assert_eq!(
        receiver_state.local_reserved_ckb_amount,
        lsp_state.remote_reserved_ckb_amount
    );
    let expected_balance = amount - reserve - open_fee;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if receiver.get_local_balance_from_channel(channel_id) == expected_balance
            && receiver
                .get_channel_actor_state(channel_id)
                .jit_reserve_credit_remaining
                == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let receiver_state = receiver.get_channel_actor_state(channel_id);
    assert_eq!(
        receiver.get_local_balance_from_channel(channel_id),
        expected_balance
    );
    assert_eq!(receiver_state.jit_reserve_credit_remaining, 0);
    assert_eq!(fund_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    let upstream_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut lsp_upstream_after = lsp.get_local_balance_from_channel(payer_lsp_chan);
    while lsp_upstream_after <= lsp_upstream_before
        && tokio::time::Instant::now() < upstream_deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
        lsp_upstream_after = lsp.get_local_balance_from_channel(payer_lsp_chan);
    }
    let lsp_upstream_delta = lsp_upstream_after - lsp_upstream_before;
    assert!(
        lsp_upstream_delta >= amount && lsp_upstream_delta <= amount + max_fee,
        "payer must NOT pay open_fee on top; expected [{amount}, {}], got {lsp_upstream_delta}",
        amount + max_fee
    );

    let sent_after = sent_txs.lock().expect("sent_txs lock").len();
    assert_eq!(
        sent_after,
        sent_before + 1,
        "funding tx must be broadcast once after preimage"
    );
}

#[tokio::test]
async fn test_jit_self_funded_reserve_aborts_without_broadcast_on_preimage_refusal_or_timeout() {
    init_tracing();

    let open_fee = 200_000_000u128;
    let min_amount = 11_000_000_000u128;
    let amount = 15_000_000_000u128;
    let (tx_recorder, sent_txs) = SendTxRecorderMiddleware::new();
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-abort-lsp".to_string()))
            .mock_chain_actor_middleware(Box::new(tx_recorder))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.self_funded_reserve = Some(true);
                config.jit.open_failure_cooldown_seconds = Some(30);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;

    let mut payer = NetworkNode::new_with_node_name("jit-abort-payer").await;
    let (middleware, _) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-abort-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    let payment_hash = *invoice.payment_hash();
    // Simulate a receiver refusing to reveal the preimage.
    receiver.store.remove_preimage(&payment_hash);
    let sent_before = sent_txs.lock().expect("sent_txs lock").len();

    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(500_000_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_failed(res.payment_hash).await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    let sent_after = sent_txs.lock().expect("sent_txs lock").len();
    assert_eq!(
        sent_after, sent_before,
        "LSP must NOT broadcast funding tx when receiver refuses preimage"
    );
    assert!(
        lsp.store.iter_pre_broadcast_jits().is_empty(),
        "pre-broadcast JIT record must be cleaned up on abort"
    );
    assert!(
        channel_ids_with_peer(&lsp, receiver.pubkey).is_empty(),
        "aborted pre-broadcast channel must be removed"
    );
}

#[tokio::test]
async fn test_jit_self_funded_reserve_falls_back_to_unsponsored_when_receiver_has_ckb() {
    init_tracing();

    let open_fee = 200_000_000u128;
    let min_amount = 11_000_000_000u128;
    let amount = 15_000_000_000u128;
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-fallback-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-fallback-payer").await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(invoice.jit_open_fee(), Some(open_fee));
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(open_fee + 20_000_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_success(res.payment_hash).await;

    let channels = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channels.len(), 1);
    let channel_id = channels[0];
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount).await,
        amount,
        "funded receiver must fund its own reserve and fall back to payer-paid open_fee"
    );
    assert!(lsp.store.iter_pre_broadcast_jits().is_empty());
}

#[tokio::test]
async fn test_jit_self_funded_reserve_rejects_below_min_amount_and_hold_invoices() {
    init_tracing();

    let open_fee = 200_000_000u128;
    let min_amount = 11_000_000_000u128;
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-invoice-rules-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let (middleware, _) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-invoice-rules-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let rpc = InvoiceBackend::new_fiber(
        receiver.store.clone(),
        Some(FiberActorRef::from_network(&receiver.network_actor)),
        Some(receiver.fiber_config.clone()),
    );

    let below_min = rpc
        .new_invoice(NewInvoiceParams {
            amount: min_amount - 1,
            description: Some("too small".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await;
    assert!(below_min.is_err(), "below jit_min_amount must be rejected");

    let hold_inv = rpc
        .new_invoice(NewInvoiceParams {
            amount: min_amount,
            description: Some("hold".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: None,
            payment_hash: Some(gen_rand_sha256_hash().into()),
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await;
    assert!(
        hold_inv.is_err(),
        "hold invoice must be rejected for self-funded reserve JIT"
    );

    // Verify one-time credit check helper: credit applies only once (0 after fulfill).
    let inv = new_receiver_jit_invoice(&receiver, 15_000_000_000).await;
    assert_eq!(inv.jit_open_fee(), None);
    let tlc_info = fiber_types::TlcInfo {
        status: fiber_types::TlcStatus::Inbound(fiber_types::InboundTlcStatus::Committed),
        tlc_id: fiber_types::TLCId::Received(0),
        amount: 5_000_000_000,
        payment_hash: *inv.payment_hash(),
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: 0,
        hash_algorithm: fiber_types::HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0u8; 32],
        is_trampoline_hop: false,
        created_at: fiber_types::CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        upstream_tlc_key: None,
        removed_confirmed_at: None,
        applied_flags: fiber_types::AppliedFlags::empty(),
    };
    assert!(crate::utils::payment::is_invoice_fulfilled_with_jit_credit(
        &inv,
        std::iter::once(&tlc_info),
        10_000_000_000,
    ));
    assert!(
        !crate::utils::payment::is_invoice_fulfilled_with_jit_credit(
            &inv,
            std::iter::once(&tlc_info),
            0,
        )
    );
}

#[test]
fn test_jit_channel_register_wire_roundtrip() {
    use crate::fiber::types::{
        FiberMessage, JitChannelRegister, JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE,
        JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE,
    };

    let reg = JitChannelRegister {
        funding_udt_type_script: None,
        max_amount: 50_000_000_000,
        open_fee: 0,
        min_amount: 0,
        flags: 0,
    };
    let encoded = FiberMessage::jit_channel_register(reg.clone()).to_molecule_bytes();
    assert_eq!(u32::from_le_bytes(encoded[..4].try_into().unwrap()), 28);
    let decoded = FiberMessage::from_molecule_slice(&encoded).expect("decode JitChannelRegister");
    assert!(matches!(
        decoded,
        FiberMessage::JitChannelRegister(ref inner) if inner == &reg
    ));
    assert!(!reg.self_funded_reserve());
    assert!(!reg.receiver_pays_open_fee());

    let reg_flagged = JitChannelRegister {
        funding_udt_type_script: None,
        max_amount: 50_000_000_000,
        open_fee: 200_000_000,
        min_amount: 11_000_000_000,
        flags: JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE | JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE,
    };
    let encoded_flagged =
        FiberMessage::jit_channel_register(reg_flagged.clone()).to_molecule_bytes();
    assert_eq!(
        u32::from_le_bytes(encoded_flagged[..4].try_into().unwrap()),
        28
    );
    let decoded_flagged = FiberMessage::from_molecule_slice(&encoded_flagged)
        .expect("decode flagged JitChannelRegister");
    assert!(matches!(
        decoded_flagged,
        FiberMessage::JitChannelRegister(ref inner) if inner == &reg_flagged
    ));
    assert!(reg_flagged.self_funded_reserve());
    assert!(reg_flagged.receiver_pays_open_fee());
}

#[tokio::test]
async fn test_jit_pre_broadcast_crash_recovery() {
    init_tracing();

    let (tx_recorder, sent_txs) = SendTxRecorderMiddleware::new();
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-crash-recovery-lsp".to_string()))
            .mock_chain_actor_middleware(Box::new(tx_recorder))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(200_000_000);
                config.jit.min_amount = Some(11_000_000_000);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;

    let peer_unauth = gen_rand_fiber_public_key();
    let unauth_ch = gen_rand_sha256_hash();
    let unauth_pay = gen_rand_sha256_hash();
    lsp.store
        .insert_pre_broadcast_jit(fiber_types::PersistedPreBroadcastJit {
            channel_id: unauth_ch,
            peer: peer_unauth,
            payment_hash: unauth_pay,
            reserve_ckb: 10_000_000_000,
            broadcast_authorized: false,
            broadcast_started: false,
            open_fee_carve_out: 0,
        });

    let peer_auth = gen_rand_fiber_public_key();
    let auth_ch = gen_rand_sha256_hash();
    let auth_pay = gen_rand_sha256_hash();
    let auth_tx = ckb_types::core::TransactionBuilder::default()
        .cell_dep(ckb_types::packed::CellDep::default())
        .input(
            ckb_types::packed::CellInput::new_builder()
                .previous_output(ckb_types::packed::OutPoint::default())
                .build(),
        )
        .output(
            ckb_types::packed::CellOutput::new_builder()
                .capacity(ckb_types::core::Capacity::shannons(10_000_000_000).pack())
                .lock(
                    ckb_types::packed::Script::new_builder()
                        .args(ckb_types::bytes::Bytes::from_static(&[0x11u8; 20]).pack())
                        .build(),
                )
                .build(),
        )
        .output_data(ckb_types::packed::Bytes::default())
        .witness([0x55u8; 85].pack())
        .build()
        .data();
    let auth_tx_hash: Hash256 = auth_tx.calc_tx_hash().into();
    let mut auth_state =
        <crate::fiber::channel::ChannelActorState as crate::store::sample::StoreSample>::samples(1)
            .into_iter()
            .next()
            .expect("sample channel state");
    auth_state.id = auth_ch;
    auth_state.state = ChannelState::AwaitingChannelReady(
        fiber_types::AwaitingChannelReadyFlags::OUR_CHANNEL_READY,
    );
    auth_state.funding_tx = Some(auth_tx);
    auth_state.funding_tx_confirmed_at = None;
    lsp.store.insert_channel_actor_state(auth_state.clone());
    auth_state.state = ChannelState::ChannelReady;
    lsp.store.insert_channel_actor_state(auth_state);
    lsp.store
        .insert_pre_broadcast_jit(fiber_types::PersistedPreBroadcastJit {
            channel_id: auth_ch,
            peer: peer_auth,
            payment_hash: auth_pay,
            reserve_ckb: 10_000_000_000,
            broadcast_authorized: true,
            broadcast_started: false,
            open_fee_carve_out: 0,
        });

    lsp.restart().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert!(
        lsp.store.get_pre_broadcast_jit(&unauth_ch).is_none(),
        "unauthorized pre-broadcast record must be deleted on restart"
    );
    let sent = sent_txs.lock().expect("sent_txs lock").clone();
    assert!(
        sent.contains(&auth_tx_hash),
        "authorized pre-broadcast funding tx must be re-broadcast on restart"
    );
}

#[tokio::test]
async fn test_jit_non_lsp_peer_cannot_forge_reserve_carve_out() {
    init_tracing();

    let mut victim = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-carve-out-victim".to_string()))
            .fiber_config_updater(|config| {
                config.auto_accept_channel_ckb_funding_amount = Some(10_000_000_000);
                config.open_channel_auto_accept_min_ckb_funding_amount = Some(10_000_000_000);
            })
            .build(),
    )
    .await;
    let mut attacker = NetworkNode::new_with_node_name("jit-carve-out-attacker").await;
    attacker.connect_to(&mut victim).await;

    let temp_channel_id = gen_rand_sha256_hash();
    let nonce = musig2::SecNonce::build(crate::gen_rand_fiber_private_key().as_ref())
        .build()
        .public_nonce();
    let forged_open = crate::fiber::types::OpenChannelV2 {
        chain_hash: crate::fiber::network::get_chain_hash(),
        channel_id: temp_channel_id,
        funding_udt_type_script: None,
        funding_amount: 20_000_000_000,
        shutdown_script: ckb_types::packed::Script::default(),
        reserved_ckb_amount: 10_000_000_000,
        funding_fee_rate: crate::fiber::channel::DEFAULT_FEE_RATE,
        commitment_fee_rate: crate::fiber::channel::DEFAULT_COMMITMENT_FEE_RATE,
        commitment_delay_epoch: ckb_types::core::EpochNumberWithFraction::new(1, 0, 1).full_value(),
        max_tlc_value_in_flight: u128::MAX,
        max_tlc_number_in_flight: 10,
        funding_pubkey: gen_rand_fiber_public_key(),
        tlc_basepoint: gen_rand_fiber_public_key(),
        first_per_commitment_point: gen_rand_fiber_public_key(),
        second_per_commitment_point: gen_rand_fiber_public_key(),
        channel_announcement_nonce: None,
        initial_commitment_nonce: nonce,
        channel_flags: crate::fiber::types::ChannelFlags::JIT_RESERVE_CARVE_OUT,
        channel_features: 1,
    };

    attacker
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::SendFiberMessage(
                crate::fiber::network::FiberMessageWithTarget::new(
                    victim.pubkey,
                    crate::fiber::types::FiberMessage::open_channel_v2(forged_open),
                ),
            ),
        ))
        .expect("send forged OpenChannelV2");

    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(
        channel_ids_with_peer(&victim, attacker.pubkey).is_empty(),
        "victim must not accept a forged JIT_RESERVE_CARVE_OUT channel from a non-LSP peer"
    );
    assert!(
        victim
            .store
            .get_jit_reserve_credit(&temp_channel_id)
            .is_none(),
        "victim must not persist reserve credit for a forged open"
    );
    assert!(
        victim
            .store
            .get_channel_states(Some(attacker.pubkey))
            .is_empty(),
        "victim must not persist any channel state for a forged open"
    );
}

#[tokio::test]
async fn test_jit_self_funded_receiver_recovers_confirmation_after_restart_without_tx_signatures() {
    init_tracing();

    let open_fee = 200_000_000u128;
    let min_amount = 11_000_000_000u128;
    let amount = 15_000_000_000u128;
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-restart-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-restart-payer").await;
    let (middleware, _) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-restart-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(500_000_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_success(res.payment_hash).await;

    let channels = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channels.len(), 1);
    let channel_id = channels[0];

    // Wait for the initial funding tx to commit on the shared mock chain.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if receiver
            .get_channel_actor_state(channel_id)
            .funding_tx_confirmed_at
            .is_some()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "initial funding tx did not confirm on receiver"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Simulate a crash where the receiver revealed the preimage (credit = 0),
    // missed `TxSignatures` (empty witnesses), and restarted before seeing confirmation.
    receiver.stop().await;
    let mut channel_state = receiver.get_channel_actor_state(channel_id);
    let funding_tx = channel_state
        .funding_tx
        .clone()
        .expect("real JIT channel must have funding_tx");
    let unsigned_tx = funding_tx
        .clone()
        .as_builder()
        .witnesses(ckb_types::packed::BytesVec::default())
        .build();
    channel_state.funding_tx = Some(unsigned_tx);
    channel_state.funding_tx_confirmed_at = None;
    receiver
        .store
        .insert_channel_actor_state_for_test(channel_state);
    receiver
        .store
        .insert_jit_reserve_credit(fiber_types::PersistedJitReserveCredit {
            channel_id,
            reserve_credit_remaining: 0,
            awaiting_funding_confirmation: true,
            reserved_tlc: None,
            applied_credit: None,
        });

    receiver.start().await;

    // `NetworkNode::start` creates a fresh in-memory `MockChainState`, so re-commit
    // the exact funding tx on the restarted node's mock chain to simulate it confirming
    // while the receiver never stored `TxSignatures` witnesses.
    let tx_status = receiver
        .submit_tx(ckb_types::prelude::IntoTransactionView::into_view(
            funding_tx,
        ))
        .await;
    assert!(
        matches!(tx_status, ckb_types::core::tx_pool::TxStatus::Committed(..)),
        "funding tx must commit on restarted mock chain, got {tx_status:?}"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let credit = receiver.store.get_jit_reserve_credit(&channel_id);
        let confirmed = receiver
            .store
            .get_channel_actor_state(&channel_id)
            .and_then(|state| state.funding_tx_confirmed_at.clone());
        if credit.is_none() && confirmed.is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "receiver did not confirm pre-broadcast JIT channel after restart (credit={credit:?}, confirmed={confirmed:?})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[test]
fn test_jit_register_rejects_unknown_flag_bits() {
    use crate::fiber::types::{FiberMessage, JitChannelRegister};
    use std::convert::TryFrom;

    let raw = JitChannelRegister {
        funding_udt_type_script: None,
        max_amount: 1000,
        open_fee: 10,
        min_amount: 100,
        flags: 0x04,
    };
    let packed: fiber_types::gen::fiber::JitChannelRegister = raw.into();
    assert!(JitChannelRegister::try_from(packed.clone()).is_err());
    let msg: fiber_types::gen::fiber::FiberMessage =
        fiber_types::gen::fiber::FiberMessage::new_builder()
            .set(packed)
            .build();
    assert!(FiberMessage::try_from(msg).is_err());
}

#[test]
fn test_jit_config_validate_rejects_invalid_combinations() {
    use crate::fiber::config::{
        FiberConfig, JitConfig, DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT,
    };

    let reserve = u128::from(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
    let base = || FiberConfig {
        chain: "devnet".to_string(),
        jit: JitConfig {
            service_enabled: Some(true),
            self_funded_reserve: Some(true),
            open_fee: Some(1_000),
            min_amount: Some(reserve + 2_000),
            max_funding: Some(reserve * 3),
            ..Default::default()
        },
        tlc_min_value: Some(500),
        ..Default::default()
    };
    assert!(base().validate().is_ok());

    let mut zero_max = base();
    zero_max.jit.max_funding = Some(0);
    assert!(zero_max.validate().is_err());

    let mut low_min = base();
    low_min.jit.min_amount = Some(reserve + 1_499);
    assert!(low_min.validate().is_err());

    let mut conflict = base();
    conflict.jit.sponsor_receiver_reserve = Some(true);
    assert!(conflict.validate().is_err());

    let mut huge_fee = base();
    huge_fee.jit.max_open_fee = Some(u128::from(u64::MAX) + 1);
    assert!(huge_fee.validate().is_err());
}

#[test]
fn test_jit_mpp_invoice_ignores_reserve_credit() {
    use crate::invoice::{Currency, InvoiceBuilder};
    use crate::utils::payment::is_invoice_fulfilled_with_jit_credit;
    use fiber_types::{
        AppliedFlags, CommitmentNumbers, HashAlgorithm, InboundTlcStatus, TLCId, TlcInfo,
        TlcStatus, NO_SHARED_SECRET,
    };

    let invoice = InvoiceBuilder::new(Currency::Fibb)
        .amount(Some(1_000))
        .allow_mpp(true)
        .payment_hash(gen_rand_sha256_hash())
        .payment_secret(gen_rand_sha256_hash())
        .build()
        .expect("mpp invoice");
    let tlc = TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(0),
        amount: 600,
        payment_hash: *invoice.payment_hash(),
        total_amount: Some(1_000),
        payment_secret: invoice.payment_secret().copied(),
        attempt_id: None,
        expiry: u64::MAX,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: NO_SHARED_SECRET,
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::empty(),
        upstream_tlc_key: None,
    };
    assert!(!is_invoice_fulfilled_with_jit_credit(
        &invoice,
        std::iter::once(&tlc),
        500
    ));
}

#[test]
fn test_jit_credit_rejected_when_invoice_amount_not_above_credit() {
    use crate::invoice::{Currency, InvoiceBuilder};
    use crate::utils::payment::is_invoice_fulfilled_with_jit_credit;
    use fiber_types::{
        AppliedFlags, CommitmentNumbers, HashAlgorithm, InboundTlcStatus, TLCId, TlcInfo,
        TlcStatus, NO_SHARED_SECRET,
    };

    let invoice = InvoiceBuilder::new(Currency::Fibb)
        .amount(Some(1_000))
        .payment_preimage(gen_rand_sha256_hash())
        .build()
        .expect("ckb invoice");
    let underpaid_tlc = TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(0),
        amount: 1,
        payment_hash: *invoice.payment_hash(),
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: u64::MAX,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: NO_SHARED_SECRET,
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::empty(),
        upstream_tlc_key: None,
    };
    assert!(!is_invoice_fulfilled_with_jit_credit(
        &invoice,
        std::iter::once(&underpaid_tlc),
        1_000
    ));
    assert!(!is_invoice_fulfilled_with_jit_credit(
        &invoice,
        std::iter::once(&underpaid_tlc),
        2_000
    ));
}

#[test]
fn test_jit_sponsor_allowed_peers_yaml_parse() {
    let pk1 = hex::encode(gen_rand_fiber_public_key().serialize());
    let pk2 = hex::encode(gen_rand_fiber_public_key().serialize());
    let yaml = format!("jit:\n  sponsor_allowed_peers:\n    - {pk1}\n    - {pk2}\n");
    let opt: <FiberConfig as ClapSerde>::Opt =
        serde_yaml::from_str(&yaml).expect("YAML parsing must not fail");
    let config = FiberConfig::from(opt);
    assert_eq!(config.jit.sponsor_allowed_peers, Some(vec![pk1, pk2]));
    assert!(config.validate().is_ok());
}

#[test]
fn test_jit_config_validate_rejects_new_audit_gaps() {
    use crate::fiber::config::{
        FiberConfig, JitConfig, DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT,
    };

    let reserve = u128::from(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
    let base = || FiberConfig {
        chain: "devnet".to_string(),
        jit: JitConfig {
            service_enabled: Some(true),
            self_funded_reserve: Some(true),
            open_fee: Some(1_000),
            min_amount: Some(reserve + 2_000),
            max_funding: Some(reserve * 3),
            ..Default::default()
        },
        tlc_min_value: Some(500),
        ..Default::default()
    };
    assert!(base().validate().is_ok());

    let mut dead_self_funded = base();
    dead_self_funded.jit.min_amount = Some(reserve + 1_000_000);
    dead_self_funded.jit.max_funding = Some(reserve * 2 + 1);
    assert!(dead_self_funded.validate().is_err());

    let mut credit_overflow = base();
    credit_overflow.jit.open_fee = Some(u128::from(u64::MAX));
    credit_overflow.jit.min_amount = Some(u128::from(u64::MAX) + reserve + 1_000);
    assert!(credit_overflow.validate().is_err());

    let mut huge_ckb_max = base();
    huge_ckb_max.jit.max_funding = Some(u128::from(u64::MAX) + 1);
    assert!(huge_ckb_max.validate().is_err());
}

#[test]
fn test_jit_hosted_tenant_config_clears_jit_fields() {
    use crate::fiber::config::{FiberConfig, JitConfig};

    let host = FiberConfig {
        jit: JitConfig {
            lsp_pubkey: Some(hex::encode(gen_rand_fiber_public_key().serialize())),
            service_enabled: Some(true),
            open_fee: Some(100),
            min_amount: Some(1_000),
            max_funding: Some(10_000),
            inbound_cushion: Some(500),
            max_amount: Some(10_000),
            max_open_fee: Some(500),
            max_inflight_opens: Some(4),
            sponsor_receiver_reserve: Some(true),
            sponsor_allowed_peers: Some(vec!["deadbeef".to_string()]),
            sponsor_max_total_ckb: Some(5_000),
            open_failure_cooldown_seconds: Some(10),
            self_funded_reserve: Some(true),
            offline_hold_seconds: Some(60),
            registration_ttl_seconds: Some(3600),
            udts: vec![jit_udt_cfg(
                "JIT UDT A",
                Some(10),
                Some(100),
                Some(1000),
                Some(100),
            )],
        },
        ..Default::default()
    };
    let tenant = host.hosted_tenant_config(std::path::PathBuf::from("/tmp/tenant"));
    assert_eq!(tenant.jit, JitConfig::default());
    assert!(!tenant.jit_service_enabled());
    assert!(!tenant.gen_node_features().supports_jit_channel());
}

#[tokio::test]
async fn test_multi_asset_jit_ckb_and_multiple_udts_in_one_session() {
    init_tracing();

    let open_fee = 2_500u128;
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-multi-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.open_fee = Some(open_fee);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.tlc_min_value = Some(500);
                config.jit.udts = vec![
                    jit_udt_cfg(
                        "JIT UDT A",
                        Some(100),
                        Some(HUGE_CKB_AMOUNT),
                        Some(u64::MAX),
                        None,
                    ),
                    jit_udt_cfg(
                        "JIT UDT B",
                        Some(200),
                        Some(HUGE_CKB_AMOUNT),
                        Some(u64::MAX),
                        None,
                    ),
                ];
            })
            .build(),
    )
    .await;

    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-multi-receiver".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u64::MAX as u128);
                config.jit.max_open_fee = Some(u64::MAX as u128);
                config.jit.udts = vec![
                    jit_udt_cfg("JIT UDT A", None, None, None, Some(u128::MAX)),
                    jit_udt_cfg("JIT UDT B", None, None, None, Some(u128::MAX)),
                ];
            })
            .build(),
    )
    .await;

    let mut payer = NetworkNode::new_with_node_name("jit-multi-payer").await;
    payer.connect_to(&mut lsp).await;
    // Public CKB channel between payer and LSP.
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    // Public UDT A channel between payer and LSP.
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            funding_udt_type_script: Some(jit_udt_script()),
            ..Default::default()
        },
    )
    .await;
    // Public UDT B channel between payer and LSP.
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            funding_udt_type_script: Some(other_udt_script()),
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 3).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    // Expect all 3 asset registrations (CKB, UDT A, UDT B) on the same session.
    // Count events without assuming strict phase ordering, because the LSP can
    // acknowledge asset 1 while the receiver is still sending assets 2 and 3.
    let mut sent = 0usize;
    let mut accepted = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while sent < 3 || accepted < 3 {
        tokio::select! {
            event = receiver.event_emitter.recv() => {
                if let Some(crate::fiber::NetworkServiceEvent::DebugEvent(
                    crate::fiber::network::DebugEvent::Common(name),
                )) = event
                {
                    if name == "JitChannelRegisterSent" {
                        sent += 1;
                    } else if name == "JitChannelRegisterAccepted" {
                        accepted += 1;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                panic!("Timed out waiting for receiver JIT registrations: sent={sent}, accepted={accepted}");
            }
        }
    }
    let mut registered = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while registered < 3 {
        tokio::select! {
            event = lsp.event_emitter.recv() => {
                if let Some(crate::fiber::NetworkServiceEvent::DebugEvent(
                    crate::fiber::network::DebugEvent::Common(name),
                )) = event
                {
                    if name == "JitChannelRegistered" {
                        registered += 1;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                panic!("Timed out waiting for LSP JIT registrations: registered={registered}");
            }
        }
    }

    // Invoice checks: CKB quotes open_fee, UDT A/B quote 0 and enforce their own min_amount, unconfigured UDT is non-JIT.
    let ckb_invoice = new_receiver_invoice(&receiver, 10_000, None).await;
    assert_eq!(
        ckb_invoice.trampoline_route_hint().copied().map(Into::into),
        Some(lsp.pubkey)
    );
    assert_eq!(ckb_invoice.jit_open_fee(), Some(open_fee));

    let udt_a_invoice = new_receiver_invoice(&receiver, 1_000, Some(jit_udt_script())).await;
    assert_eq!(
        udt_a_invoice
            .trampoline_route_hint()
            .copied()
            .map(Into::into),
        Some(lsp.pubkey)
    );
    assert_eq!(udt_a_invoice.jit_open_fee(), None);

    let udt_b_invoice = new_receiver_invoice(&receiver, 1_200, Some(other_udt_script())).await;
    assert_eq!(
        udt_b_invoice
            .trampoline_route_hint()
            .copied()
            .map(Into::into),
        Some(lsp.pubkey)
    );
    assert_eq!(udt_b_invoice.jit_open_fee(), None);

    let unconfigured_invoice = new_receiver_invoice(&receiver, 500, Some(third_udt_script())).await;
    assert!(unconfigured_invoice.trampoline_route_hint().is_none());
    assert!(unconfigured_invoice.jit_open_fee().is_none());

    // Per-asset min_amount enforcement at invoice creation.
    let rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    assert!(rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: 99,
            description: Some("udt-a-too-small".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: Some(jit_udt_script().into()),
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await
        .is_err());
    assert!(rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: 199,
            description: Some("udt-b-too-small".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: Some(other_udt_script().into()),
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await
        .is_err());

    // Pay CKB, UDT A, and UDT B invoices sequentially through the same session.
    for invoice in [&ckb_invoice, &udt_a_invoice, &udt_b_invoice] {
        let res = payer
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                max_fee_amount: Some(10_000),
                ..Default::default()
            })
            .await
            .expect("send multi-asset JIT payment");
        payer.wait_until_success(res.payment_hash).await;
    }

    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 3);
    assert_eq!(channel_ids_with_peer(&lsp, receiver.pubkey).len(), 3);
}

#[tokio::test]
async fn test_jit_sdk_signed_same_lock_group_multi_input_funding_survives_cold_reload() {
    use crate::ckb::contracts::{get_cell_deps_by_contracts, Contract};
    use crate::ckb::{
        funding_tx_witnesses_complete, funding_tx_witnesses_complete_with_lock_groups,
        lock_group_leading_witness_indices, validate_post_broadcast_funding_witnesses, LocalSigner,
    };
    use crate::store::open_store;
    use ckb_sdk::traits::OffchainTransactionDependencyProvider;
    use ckb_types::core::{Capacity, TransactionView};
    use ckb_types::packed::{Byte32, CellInput, CellOutput, OutPoint};
    use ckb_types::prelude::{Builder, Entity, Pack, Unpack};

    let secret_key = secp256k1::SecretKey::from_slice(&[7u8; 32]).unwrap();
    let signer = LocalSigner::new(secret_key);
    let local_lock = ckb_types::packed::Script::new_builder()
        .code_hash(ckb_sdk::constants::SIGHASH_TYPE_HASH.pack())
        .hash_type(ckb_types::core::ScriptHashType::Type)
        .args(ckb_types::bytes::Bytes::copy_from_slice(signer.pubkey_hash()).pack())
        .build();
    let other_lock = ckb_types::packed::Script::new_builder()
        .code_hash(ckb_sdk::constants::SIGHASH_TYPE_HASH.pack())
        .hash_type(ckb_types::core::ScriptHashType::Type)
        .args(ckb_types::bytes::Bytes::from_static(&[0x42u8; 20]).pack())
        .build();
    let cell_deps = get_cell_deps_by_contracts(vec![Contract::Secp256k1Lock])
        .await
        .expect("secp256k1 cell deps");

    let input_0 = OutPoint::new(Byte32::from_slice(&[1u8; 32]).unwrap(), 0);
    let input_1 = OutPoint::new(Byte32::from_slice(&[2u8; 32]).unwrap(), 0);
    let input_cell = CellOutput::new_builder()
        .capacity(Capacity::shannons(100_000_000_000).pack())
        .lock(local_lock.clone())
        .build();
    let funding_output = CellOutput::new_builder()
        .capacity(Capacity::shannons(199_000_000_000).pack())
        .lock(
            ckb_types::packed::Script::new_builder()
                .args(ckb_types::bytes::Bytes::from_static(&[0x11u8; 20]).pack())
                .build(),
        )
        .build();

    let mut provider = OffchainTransactionDependencyProvider::default();
    provider.cells.insert(
        (input_0.tx_hash().unpack(), 0),
        (input_cell.clone(), ckb_types::bytes::Bytes::new()),
    );
    provider.cells.insert(
        (input_1.tx_hash().unpack(), 0),
        (input_cell.clone(), ckb_types::bytes::Bytes::new()),
    );

    let placeholder = ckb_types::packed::WitnessArgs::new_builder()
        .lock(Some(ckb_types::bytes::Bytes::from(vec![0u8; 65])).pack())
        .build()
        .as_bytes()
        .pack();
    let unsigned_tx = TransactionView::new_advanced_builder()
        .cell_deps(cell_deps)
        .input(CellInput::new(input_0.clone(), 0))
        .input(CellInput::new(input_1.clone(), 0))
        .output(funding_output)
        .output_data(ckb_types::packed::Bytes::default())
        .witnesses(vec![placeholder, ckb_types::packed::Bytes::default()])
        .build();

    let allowed = std::collections::HashSet::from([input_0.clone(), input_1.clone()]);
    let signed_tx = signer
        .sign_funding_tx_with_provider(
            unsigned_tx.clone().into(),
            &provider,
            &local_lock,
            Some(&allowed),
        )
        .await
        .expect("ckb-sdk must sign same-lock-group multi-input tx")
        .into_inner()
        .expect("signed funding tx");
    let signed_packed = signed_tx.data();
    let signed_witnesses: Vec<Vec<u8>> = signed_packed
        .witnesses()
        .into_iter()
        .map(|w| w.unpack())
        .collect();

    assert_eq!(signed_packed.raw().inputs().len(), 2);
    assert!(
        signed_witnesses
            .first()
            .is_some_and(|w| !w.is_empty() && !crate::ckb::is_secp_sighash_placeholder_witness(w)),
        "leading lock-group witness must contain a real signature"
    );
    assert!(
        signed_witnesses.get(1).is_none_or(|w| w.is_empty()),
        "second input in the same lock group must keep an empty or omitted witness"
    );

    let same_group_leaders =
        lock_group_leading_witness_indices(&[local_lock.clone(), local_lock.clone()]);
    assert_eq!(same_group_leaders, vec![0]);
    assert!(funding_tx_witnesses_complete(&signed_packed));
    assert!(funding_tx_witnesses_complete_with_lock_groups(
        &signed_packed,
        Some(&same_group_leaders),
    ));
    assert!(validate_post_broadcast_funding_witnesses(
        &unsigned_tx.data(),
        &signed_witnesses,
        Some(&same_group_leaders),
    )
    .is_ok());

    // Negative cases: placeholder, empty, and distinct-lock-group missing second witness.
    assert!(!funding_tx_witnesses_complete(&unsigned_tx.data()));
    assert!(validate_post_broadcast_funding_witnesses(&unsigned_tx.data(), &[], None).is_err());
    let distinct_group_leaders =
        lock_group_leading_witness_indices(&[local_lock.clone(), other_lock]);
    assert_eq!(distinct_group_leaders, vec![0, 1]);
    assert!(!funding_tx_witnesses_complete_with_lock_groups(
        &signed_packed,
        Some(&distinct_group_leaders),
    ));
    assert!(validate_post_broadcast_funding_witnesses(
        &unsigned_tx.data(),
        &signed_witnesses,
        Some(&distinct_group_leaders),
    )
    .is_err());

    // End-to-end pre-broadcast JIT open with real ckb-sdk same-lock-group multi-input signing
    // followed by a true cold RocksDB store reload on both LSP and receiver.
    #[derive(Clone, Debug)]
    struct SdkSameLockGroupFundingMiddleware {
        secret_key: secp256k1::SecretKey,
        local_lock: ckb_types::packed::Script,
        input_0: OutPoint,
        input_1: OutPoint,
        input_cell: CellOutput,
        cell_deps: Vec<ckb_types::packed::CellDep>,
        sdk_tx_hashes: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<Hash256>>>,
        captured_signed_witnesses: std::sync::Arc<std::sync::Mutex<Option<Vec<Vec<u8>>>>>,
    }

    #[async_trait::async_trait]
    impl crate::ckb::tests::test_utils::MockChainActorMiddleware for SdkSameLockGroupFundingMiddleware {
        async fn handle(
            &mut self,
            _inner_self: ractor::ActorRef<crate::ckb::CkbChainMessage>,
            message: crate::ckb::CkbChainMessage,
            state: &mut crate::ckb::tests::test_utils::MockChainActorState,
        ) -> Result<Option<crate::ckb::CkbChainMessage>, ractor::ActorProcessingErr> {
            match message {
                crate::ckb::CkbChainMessage::Fund(mut tx, request, reply)
                    if request.sponsor_remote_reserve =>
                {
                    let capacity = (request.local_amount as u64)
                        .saturating_add(request.local_reserved_ckb_amount)
                        .saturating_add(request.remote_reserved_ckb_amount);
                    let funding_output = CellOutput::new_builder()
                        .capacity(Capacity::shannons(capacity).pack())
                        .lock(request.script.clone())
                        .build();
                    let placeholder = ckb_types::packed::WitnessArgs::new_builder()
                        .lock(Some(ckb_types::bytes::Bytes::from(vec![0u8; 65])).pack())
                        .build()
                        .as_bytes()
                        .pack();
                    let built = TransactionView::new_advanced_builder()
                        .cell_deps(self.cell_deps.clone())
                        .input(CellInput::new(self.input_0.clone(), 0))
                        .input(CellInput::new(self.input_1.clone(), 0))
                        .output(funding_output)
                        .output_data(ckb_types::packed::Bytes::default())
                        .witnesses(vec![placeholder, ckb_types::packed::Bytes::default()])
                        .build();
                    self.sdk_tx_hashes
                        .lock()
                        .expect("sdk_tx_hashes lock")
                        .insert(built.hash().into());
                    tx.update_for_self(built);
                    let _ = reply.send(Ok(tx));
                    return Ok(None);
                }
                crate::ckb::CkbChainMessage::Sign(tx, reply) => {
                    let is_sdk_tx = tx.as_ref().is_some_and(|view| {
                        self.sdk_tx_hashes
                            .lock()
                            .expect("sdk_tx_hashes lock")
                            .contains(&view.hash().into())
                    });
                    if is_sdk_tx {
                        let mut provider = OffchainTransactionDependencyProvider::default();
                        provider.cells.insert(
                            (self.input_0.tx_hash().unpack(), 0),
                            (self.input_cell.clone(), ckb_types::bytes::Bytes::new()),
                        );
                        provider.cells.insert(
                            (self.input_1.tx_hash().unpack(), 0),
                            (self.input_cell.clone(), ckb_types::bytes::Bytes::new()),
                        );
                        let signer = LocalSigner::new(self.secret_key);
                        let allowed = std::collections::HashSet::from([
                            self.input_0.clone(),
                            self.input_1.clone(),
                        ]);
                        let signed = signer
                            .sign_funding_tx_with_provider(
                                tx,
                                &provider,
                                &self.local_lock,
                                Some(&allowed),
                            )
                            .await
                            .expect("ckb-sdk sign JIT funding tx");
                        let wits: Vec<Vec<u8>> = signed
                            .as_ref()
                            .expect("signed tx")
                            .witnesses()
                            .into_iter()
                            .map(|w| w.unpack())
                            .collect();
                        *self
                            .captured_signed_witnesses
                            .lock()
                            .expect("captured_signed_witnesses lock") = Some(wits);
                        let _ = reply.send(Ok(signed));
                        return Ok(None);
                    }
                    return Ok(Some(crate::ckb::CkbChainMessage::Sign(tx, reply)));
                }
                crate::ckb::CkbChainMessage::SendTx(checked_tx, reply) => {
                    let tx_hash: Hash256 = checked_tx.hash().into();
                    let is_sdk_tx = self
                        .sdk_tx_hashes
                        .lock()
                        .expect("sdk_tx_hashes lock")
                        .contains(&tx_hash);
                    if is_sdk_tx {
                        let tx = checked_tx.into_tx();
                        let tx_status = ckb_types::core::tx_pool::TxStatus::Committed(
                            0,
                            ckb_types::H256::default(),
                            0,
                        );
                        let mut guard = state.shared.write().unwrap();
                        guard.tx_notifications.send(
                            crate::ckb::tests::test_utils::MockTxNotification::Tx(
                                crate::ckb::CkbTxTracingResult::new(tx_hash, tx_status.clone()),
                            ),
                        );
                        guard.txs.insert(
                            tx_hash,
                            crate::ckb::GetTxResponse {
                                transaction: Some(tx),
                                tx_status,
                            },
                        );
                        drop(guard);
                        let _ = reply.send(Ok(()));
                        return Ok(None);
                    }
                    return Ok(Some(crate::ckb::CkbChainMessage::SendTx(checked_tx, reply)));
                }
                other => return Ok(Some(other)),
            }
        }

        fn clone_box(&self) -> Box<dyn crate::ckb::tests::test_utils::MockChainActorMiddleware> {
            Box::new(self.clone())
        }
    }

    #[derive(Clone, Debug)]
    struct SdkReceiverZeroBalanceMiddleware {
        sdk_tx_hashes: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<Hash256>>>,
    }

    #[async_trait::async_trait]
    impl crate::ckb::tests::test_utils::MockChainActorMiddleware for SdkReceiverZeroBalanceMiddleware {
        async fn handle(
            &mut self,
            _inner_self: ractor::ActorRef<crate::ckb::CkbChainMessage>,
            message: crate::ckb::CkbChainMessage,
            state: &mut crate::ckb::tests::test_utils::MockChainActorState,
        ) -> Result<Option<crate::ckb::CkbChainMessage>, ractor::ActorProcessingErr> {
            match message {
                crate::ckb::CkbChainMessage::Fund(_, _, reply) => {
                    let _ = reply.send(Err(crate::ckb::FundingError::DeadCell));
                    Ok(None)
                }
                crate::ckb::CkbChainMessage::GetSpendableCkbBalance { reply, .. } => {
                    let _ = reply.send(Ok(0));
                    Ok(None)
                }
                crate::ckb::CkbChainMessage::SendTx(checked_tx, reply) => {
                    let tx_hash: Hash256 = checked_tx.hash().into();
                    let is_sdk_tx = self
                        .sdk_tx_hashes
                        .lock()
                        .expect("sdk_tx_hashes lock")
                        .contains(&tx_hash);
                    if is_sdk_tx {
                        let tx = checked_tx.into_tx();
                        let tx_status = ckb_types::core::tx_pool::TxStatus::Committed(
                            0,
                            ckb_types::H256::default(),
                            0,
                        );
                        let mut guard = state.shared.write().unwrap();
                        guard.tx_notifications.send(
                            crate::ckb::tests::test_utils::MockTxNotification::Tx(
                                crate::ckb::CkbTxTracingResult::new(tx_hash, tx_status.clone()),
                            ),
                        );
                        guard.txs.insert(
                            tx_hash,
                            crate::ckb::GetTxResponse {
                                transaction: Some(tx),
                                tx_status,
                            },
                        );
                        drop(guard);
                        let _ = reply.send(Ok(()));
                        return Ok(None);
                    }
                    Ok(Some(crate::ckb::CkbChainMessage::SendTx(checked_tx, reply)))
                }
                other => Ok(Some(other)),
            }
        }

        fn clone_box(&self) -> Box<dyn crate::ckb::tests::test_utils::MockChainActorMiddleware> {
            Box::new(self.clone())
        }
    }

    init_tracing();
    let sdk_tx_hashes =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let captured_signed_witnesses = std::sync::Arc::new(std::sync::Mutex::new(None));
    let lsp_middleware = SdkSameLockGroupFundingMiddleware {
        secret_key,
        local_lock: local_lock.clone(),
        input_0,
        input_1,
        input_cell,
        cell_deps: get_cell_deps_by_contracts(vec![Contract::Secp256k1Lock])
            .await
            .expect("secp256k1 cell deps")
            .into_iter()
            .collect(),
        sdk_tx_hashes: sdk_tx_hashes.clone(),
        captured_signed_witnesses: captured_signed_witnesses.clone(),
    };
    let receiver_middleware = SdkReceiverZeroBalanceMiddleware {
        sdk_tx_hashes: sdk_tx_hashes.clone(),
    };

    let open_fee = 200_000_000u128;
    let min_amount = 11_000_000_000u128;
    let amount = 15_000_000_000u128;
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-sdk-lock-group-lsp".to_string()))
            .mock_chain_actor_middleware(Box::new(lsp_middleware))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-sdk-lock-group-payer").await;
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-sdk-lock-group-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(receiver_middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(500_000_000),
            ..Default::default()
        })
        .await
        .expect("send payment");
    payer.wait_until_success(res.payment_hash).await;

    let channels = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channels.len(), 1);
    let channel_id = channels[0];

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let lsp_confirmed = lsp
            .get_channel_actor_state(channel_id)
            .funding_tx_confirmed_at
            .is_some();
        let receiver_confirmed = receiver
            .get_channel_actor_state(channel_id)
            .funding_tx_confirmed_at
            .is_some();
        if lsp_confirmed && receiver_confirmed {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "SDK-signed JIT funding tx did not confirm on both LSP ({lsp_confirmed}) and receiver ({receiver_confirmed})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let sdk_wits = captured_signed_witnesses
        .lock()
        .expect("captured_signed_witnesses lock")
        .clone()
        .expect("LSP must have signed JIT funding tx via ckb-sdk");
    assert!(
        sdk_wits
            .first()
            .is_some_and(|w| !w.is_empty() && !crate::ckb::is_secp_sighash_placeholder_witness(w)),
        "ckb-sdk must sign leading lock-group witness"
    );
    assert!(
        sdk_wits.get(1).is_none_or(|w| w.is_empty()),
        "second input in the same lock group must keep an empty or omitted witness"
    );

    let find_store_dir = |base_dir: &std::path::Path| -> std::path::PathBuf {
        std::fs::read_dir(base_dir)
            .expect("read node base_dir")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.is_dir() && p.file_name().is_some_and(|n| n != "ckb"))
            .expect("node store directory")
    };
    let lsp_base = lsp.base_dir.clone();
    let lsp_store_dir = find_store_dir(std::path::Path::new(lsp_base.to_str()));
    let receiver_base = receiver.base_dir.clone();
    let receiver_store_dir = find_store_dir(std::path::Path::new(receiver_base.to_str()));

    lsp.stop().await;
    drop(lsp);
    receiver.stop().await;
    drop(receiver);

    let cold_lsp = open_store(&lsp_store_dir).expect("cold reopen lsp store");
    let cold_receiver = open_store(&receiver_store_dir).expect("cold reopen receiver store");
    for (side, store) in [("lsp", &cold_lsp), ("receiver", &cold_receiver)] {
        let reloaded = store
            .get_channel_actor_state(&channel_id)
            .unwrap_or_else(|| panic!("{side} reloaded channel state"));
        let funding_tx = reloaded
            .funding_tx
            .as_ref()
            .unwrap_or_else(|| panic!("{side} reloaded funding_tx"));
        assert_eq!(funding_tx.raw().inputs().len(), 2, "{side} input count");
        assert!(
            funding_tx_witnesses_complete(funding_tx),
            "{side} cold-reloaded funding_tx must pass lock-group completeness check"
        );
        let reloaded_witnesses: Vec<Vec<u8>> = funding_tx
            .witnesses()
            .into_iter()
            .map(|w| w.unpack())
            .collect();
        assert_eq!(
            reloaded_witnesses, sdk_wits,
            "{side} cold-reloaded witnesses must match ckb-sdk-signed witnesses"
        );
    }
}

#[tokio::test]
async fn test_jit_abandon_unknown_outcome_retains_recovery_record_and_close_persists_before_reply()
{
    init_tracing();

    struct DropAbandonReplyActor;

    #[async_trait::async_trait]
    impl ractor::Actor for DropAbandonReplyActor {
        type Msg = crate::fiber::channel::ChannelActorMessage;
        type State = ();
        type Arguments = ();

        async fn pre_start(
            &self,
            _myself: ractor::ActorRef<Self::Msg>,
            _args: Self::Arguments,
        ) -> Result<Self::State, ractor::ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _myself: ractor::ActorRef<Self::Msg>,
            message: Self::Msg,
            _state: &mut Self::State,
        ) -> Result<(), ractor::ActorProcessingErr> {
            // Drop `AbandonPreBroadcastJit`'s reply port without answering so
            // `call_t!` immediately returns an unknown-outcome messaging error.
            let _ = message;
            Ok(())
        }
    }

    let lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-abandon-unknown".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(200_000_000);
                config.jit.min_amount = Some(11_000_000_000);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;

    let channel_id = gen_rand_sha256_hash();
    let payment_hash = gen_rand_sha256_hash();
    let peer = gen_rand_fiber_public_key();
    let (dummy_actor, _) = ractor::Actor::spawn(None, DropAbandonReplyActor, ())
        .await
        .expect("spawn dummy channel actor");
    ractor::call!(lsp.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::Test(
            crate::TestCommand::InstallChannelActor(channel_id, dummy_actor, reply),
        ))
    })
    .expect("install dummy channel actor");

    lsp.store
        .insert_pre_broadcast_jit(fiber_types::PersistedPreBroadcastJit {
            channel_id,
            peer,
            payment_hash,
            reserve_ckb: 10_000_000_000,
            broadcast_authorized: false,
            broadcast_started: false,
            open_fee_carve_out: 0,
        });

    lsp.network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::PreBroadcastJitTimeout(channel_id, payment_hash),
        ))
        .expect("send PreBroadcastJitTimeout");
    tokio::time::sleep(Duration::from_millis(150)).await;

    let retained = lsp
        .store
        .get_pre_broadcast_jit(&channel_id)
        .expect("unknown abandon outcome must retain PersistedPreBroadcastJit");
    assert!(!retained.broadcast_authorized);
    assert!(!retained.broadcast_started);
    assert_eq!(retained.payment_hash, payment_hash);
}

#[tokio::test]
async fn test_jit_active_invoice_lookup_udt_hold_and_lifecycle() {
    use crate::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
    use crate::store::open_store;

    let temp_dir = tempfile::tempdir().expect("temp dir");
    let store_path = temp_dir.path().to_path_buf();
    let lsp_pubkey = gen_rand_fiber_public_key();
    let udt_script = jit_udt_script();
    let udt_opt = Some(udt_script.clone());

    let udt_hold_hash = gen_rand_sha256_hash();
    let ckb_hold_hash = gen_rand_sha256_hash();
    let ckb_preimage = gen_rand_sha256_hash();
    let ckb_regular_hash = ckb_preimage; // payment_hash doesn't need to match preimage for store lookup

    let make_invoice = |hash: Hash256, amount: u128, udt: Option<ckb_types::packed::Script>| {
        let mut builder = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(hash)
            .trampoline_route_hint(lsp_pubkey.into())
            .allow_trampoline_routing(true);
        if let Some(script) = udt {
            builder = builder.udt_type_script(script);
        }
        let privkey = crate::gen_rand_fiber_private_key();
        builder
            .build_with_sign(|h| secp256k1::SECP256K1.sign_ecdsa_recoverable(h, &privkey.0))
            .expect("build invoice")
    };

    {
        let store = open_store(&store_path).expect("open store");
        let udt_hold = make_invoice(udt_hold_hash, 1_000, udt_opt.clone());
        let ckb_hold = make_invoice(ckb_hold_hash, 20_000_000_000, None);
        let ckb_regular = make_invoice(ckb_regular_hash, 20_000_000_000, None);

        store
            .insert_invoice(udt_hold, None)
            .expect("insert udt hold");
        store
            .insert_invoice(ckb_hold, None)
            .expect("insert ckb hold");

        assert!(store.has_active_jit_invoice(&lsp_pubkey, &udt_opt, 1_000, false));
        assert!(!store.has_active_jit_invoice(&lsp_pubkey, &udt_opt, 1_001, false));
        assert!(!store.has_active_jit_invoice(&lsp_pubkey, &udt_opt, 1_000, true));

        // CKB hold invoice is rejected when require_preimage is true.
        assert!(!store.has_active_jit_invoice(&lsp_pubkey, &None, 10_000_000_000, true));
        assert!(store.has_active_jit_invoice(&lsp_pubkey, &None, 10_000_000_000, false));

        // Inserting a regular CKB invoice updates the initialized in-memory index.
        store
            .insert_invoice(ckb_regular, Some(ckb_preimage))
            .expect("insert ckb regular");
        assert!(store.has_active_jit_invoice(&lsp_pubkey, &None, 10_000_000_000, true));

        // Cancelling removes it immediately from the active index.
        store
            .update_invoice_status(&udt_hold_hash, CkbInvoiceStatus::Cancelled)
            .expect("cancel udt hold");
        assert!(!store.has_active_jit_invoice(&lsp_pubkey, &udt_opt, 1_000, false));
    }

    // Cold reload hydrates only open invoices.
    let reopened = open_store(&store_path).expect("reopen store");
    assert!(!reopened.has_active_jit_invoice(&lsp_pubkey, &udt_opt, 1_000, false));
    assert!(reopened.has_active_jit_invoice(&lsp_pubkey, &None, 10_000_000_000, true));
}

#[tokio::test]
async fn test_jit_pre_broadcast_rejects_pre_confirmation_shutdown() {
    init_tracing();

    let lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-preconf-shutdown-lsp".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(200_000_000);
                config.jit.min_amount = Some(11_000_000_000);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let remote_pubkey = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();

    let mut pb_state =
        <crate::fiber::channel::ChannelActorState as crate::store::sample::StoreSample>::samples(1)
            .into_iter()
            .next()
            .expect("sample channel state");
    pb_state.state = ChannelState::ChannelReady;
    pb_state.awaiting_funding_confirmation = true;
    pb_state.funding_tx_broadcast = false;
    pb_state.funding_tx_confirmed_at = None;
    pb_state.connectivity_state = fiber_types::ChannelConnectivityState::Online;
    pb_state.pre_broadcast_jit_payment_hash = Some(payment_hash);
    pb_state.pre_broadcast_jit_authorized = false;
    // Ensure session nonce owner matches local funding key so `handle_peer_message` reaches
    // `receive_shutdown_v2` rather than failing early on the sample nonce metadata.
    pb_state.session.own.owner = pb_state.local_channel_public_keys.funding_pubkey;
    pb_state.session.own.purpose = fiber_types::NoncePurposeV2::Commitment;
    lsp.store
        .insert_channel_actor_state_for_test(pb_state.clone());

    let actor = crate::fiber::channel::ChannelActor::new(
        lsp.pubkey,
        remote_pubkey,
        lsp.network_actor.clone(),
        lsp.store.clone(),
        None,
    );

    let coop_err = actor
        .handle_shutdown_command(
            &mut pb_state,
            crate::fiber::channel::ShutdownCommand {
                close_script: None,
                fee_rate: None,
                force: false,
            },
        )
        .await
        .expect_err("cooperative shutdown must fail while awaiting funding confirmation");
    assert!(
        coop_err.to_string().contains("funding confirmation"),
        "unexpected cooperative shutdown error: {coop_err}"
    );

    let force_err = actor
        .handle_shutdown_command(
            &mut pb_state,
            crate::fiber::channel::ShutdownCommand {
                close_script: None,
                fee_rate: None,
                force: true,
            },
        )
        .await
        .expect_err("force shutdown must fail before funding tx broadcast");
    assert!(
        force_err
            .to_string()
            .contains("before its funding transaction is broadcast"),
        "unexpected force shutdown error: {force_err}"
    );

    // Verify peer-initiated ShutdownV2 is also rejected while awaiting_funding_confirmation.
    let recv_actor = crate::fiber::channel::ChannelActor::new(
        lsp.pubkey,
        remote_pubkey,
        lsp.network_actor.clone(),
        lsp.store.clone(),
        None,
    );
    struct SinkActor;
    #[async_trait::async_trait]
    impl ractor::Actor for SinkActor {
        type Msg = crate::fiber::channel::ChannelActorMessage;
        type State = ();
        type Arguments = ();
        async fn pre_start(
            &self,
            _: ractor::ActorRef<Self::Msg>,
            _: (),
        ) -> Result<(), ractor::ActorProcessingErr> {
            Ok(())
        }
        async fn handle(
            &self,
            _: ractor::ActorRef<Self::Msg>,
            _: Self::Msg,
            _: &mut (),
        ) -> Result<(), ractor::ActorProcessingErr> {
            Ok(())
        }
    }
    let (sink_ref, _) = ractor::Actor::spawn(None, SinkActor, ())
        .await
        .expect("spawn sink");
    let shutdown_msg =
        crate::fiber::types::FiberChannelMessage::ShutdownV2(crate::fiber::types::ShutdownV2 {
            channel_id: pb_state.id,
            close_script: pb_state.get_local_shutdown_script(),
            fee_rate: pb_state.commitment_fee_rate,
            closing_nonce: musig2::SecNonce::build(crate::gen_rand_fiber_private_key().as_ref())
                .build()
                .public_nonce(),
        });
    let peer_err = recv_actor
        .handle_peer_message(&sink_ref, &mut pb_state, shutdown_msg)
        .await
        .expect_err("peer ShutdownV2 must fail while awaiting funding confirmation");
    assert!(
        peer_err.to_string().contains("Invalid V2 shutdown state"),
        "unexpected peer ShutdownV2 error: {peer_err}"
    );
}

#[test]
fn test_jit_receiver_pays_open_fee_without_self_funded_reserve_does_not_waive_open_fee() {
    let lsp = gen_rand_fiber_public_key();
    let session = crate::fiber::jit::JitSession::new(crate::fiber::config::JitChannelConfig {
        lsp_pubkey: Some(lsp),
        max_amount: Some(u128::MAX),
        max_open_fee: Some(u128::MAX),
        ..crate::fiber::config::JitChannelConfig::default()
    });
    let reg_without_reserve = session
        .outbound_register(&None, false)
        .expect("ckb outbound register");
    assert_eq!(
        reg_without_reserve.flags & crate::fiber::types::JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE,
        0
    );
    assert_eq!(
        reg_without_reserve.flags & crate::fiber::types::JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE,
        0,
        "RECEIVER_PAYS_OPEN_FEE must never be set without SELF_FUNDED_RESERVE"
    );

    let reg_with_reserve = session
        .outbound_register(&None, true)
        .expect("ckb outbound register with reserve");
    assert_ne!(
        reg_with_reserve.flags & crate::fiber::types::JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE,
        0
    );
    assert_ne!(
        reg_with_reserve.flags & crate::fiber::types::JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE,
        0
    );
}

#[tokio::test]
async fn test_jit_second_invoice_after_zero_cushion_enforces_jit_rules_and_inflight_tlc_open() {
    init_tracing();

    let open_fee = 200_000_000u128;
    let min_amount = 1_000_000_000u128;
    let amount = 5_000_000_000u128;
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-zero-cushion-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.inbound_cushion = Some(0);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-zero-cushion-payer").await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let first_invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(first_invoice.jit_open_fee(), Some(open_fee));
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(first_invoice.to_string()),
            max_fee_amount: Some(open_fee + 20_000_000),
            ..Default::default()
        })
        .await
        .expect("send first payment");
    payer.wait_until_success(res.payment_hash).await;

    // With inbound_cushion == 0, the channel now has zero usable inbound liquidity,
    // so the second invoice must still enforce JIT rules and quote open_fee.
    let second_invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(
        second_invoice.jit_open_fee(),
        Some(open_fee),
        "zero-cushion channel must not suppress JIT open fee on next invoice"
    );

    let rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    let below_min = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: min_amount - 1,
            description: Some("below-min".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: None,
            allow_trampoline_routing: None,
        })
        .await;
    assert!(
        below_min.is_err(),
        "zero-cushion ready channel must still enforce JIT min_amount"
    );
    let mpp_res = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount,
            description: Some("mpp".to_string()),
            currency: fiber_json_types::Currency::Fibd,
            payment_preimage: Some(gen_rand_sha256_hash().into()),
            payment_hash: None,
            expiry: None,
            fallback_address: None,
            final_expiry_delta: None,
            udt_type_script: None,
            hash_algorithm: None,
            allow_mpp: Some(true),
            allow_trampoline_routing: None,
        })
        .await;
    assert!(
        mpp_res.is_err(),
        "zero-cushion ready channel must reject MPP invoice without usable inbound balance"
    );
}

#[test]
fn test_jit_realistic_max_amount_accepts_ckb_payment_plus_reserve() {
    let lsp = gen_rand_fiber_public_key();
    let max_amount = 10_000_000_000u128;
    let reserved = 9_900_000_000u64;
    let mut session = crate::fiber::jit::JitSession::new(crate::fiber::config::JitChannelConfig {
        lsp_pubkey: Some(lsp),
        max_amount: Some(max_amount),
        max_open_fee: Some(u128::MAX),
        ..crate::fiber::config::JitChannelConfig::default()
    });
    session.record_outbound_register(None, false, false);
    assert!(session.accept_lsp(
        lsp,
        &crate::fiber::types::JitChannelRegister {
            funding_udt_type_script: None,
            max_amount,
            open_fee: 0,
            min_amount: 0,
            flags: 0,
        },
    ));

    let nonce = musig2::SecNonce::build(crate::gen_rand_fiber_private_key().as_ref())
        .build()
        .public_nonce();
    let mut valid_open = crate::fiber::types::OpenChannelV2 {
        chain_hash: Hash256::default(),
        channel_id: Hash256::default(),
        funding_udt_type_script: None,
        // On the wire `OpenChannelV2.funding_amount` is already `to_local_amount`
        // (total funding minus `reserved_ckb_amount`).
        funding_amount: max_amount,
        shutdown_script: ckb_types::packed::Script::default(),
        reserved_ckb_amount: reserved,
        funding_fee_rate: 0,
        commitment_fee_rate: 0,
        commitment_delay_epoch: 0,
        max_tlc_value_in_flight: max_amount,
        max_tlc_number_in_flight: 1,
        funding_pubkey: gen_rand_fiber_public_key(),
        tlc_basepoint: gen_rand_fiber_public_key(),
        first_per_commitment_point: gen_rand_fiber_public_key(),
        second_per_commitment_point: gen_rand_fiber_public_key(),
        channel_announcement_nonce: None,
        initial_commitment_nonce: nonce.clone(),
        channel_flags: fiber_types::ChannelFlags::empty(),
        channel_features: 1,
    };
    assert!(matches!(
        session.classify_open(lsp, &valid_open, false, 1, || true),
        crate::fiber::jit::JitInboundOpen::Accept
    ));

    valid_open.funding_amount = max_amount + 1;
    assert!(matches!(
        session.classify_open(lsp, &valid_open, false, 1, || true),
        crate::fiber::jit::JitInboundOpen::Abort(_)
    ));
}

#[tokio::test]
async fn test_jit_active_invoice_cache_cleared_on_restore_and_remove_preimage() {
    use crate::invoice::{Currency, InvoiceBuilder, InvoiceStore, PreimageStore};
    use crate::store::open_store;
    use crate::tests::test_utils::TempDir;
    use fiber_store::StorageBackend;

    let tmp = TempDir::new("jit_cache_restore_preimage");
    let backup_dir = tmp.as_ref().join("backup");
    let store_path = tmp.as_ref().join("store");
    let lsp_pubkey = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();
    let preimage = gen_rand_sha256_hash();

    let privkey = crate::gen_rand_fiber_private_key();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(20_000_000_000))
        .payment_hash(payment_hash)
        .trampoline_route_hint(lsp_pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|h| secp256k1::SECP256K1.sign_ecdsa_recoverable(h, &privkey.0))
        .expect("build invoice");

    let store = open_store(&store_path).expect("open store");
    // Take a backup while the store has no invoices.
    store.backup(&backup_dir).expect("backup empty store");

    store
        .insert_invoice(invoice, Some(preimage))
        .expect("insert invoice");
    assert!(store.has_active_jit_invoice(&lsp_pubkey, &None, 10_000_000_000, true));

    // remove_preimage must clear entry.has_preimage in the active invoice cache.
    store.remove_preimage(&payment_hash);
    assert!(!store.has_active_jit_invoice(&lsp_pubkey, &None, 10_000_000_000, true));
    assert!(store.has_active_jit_invoice(&lsp_pubkey, &None, 10_000_000_000, false));

    // Restoring the empty backup must clear the in-memory active_jit_invoices cache
    // (and reopening the restored store path must report no active JIT invoice).
    store
        .restore(&backup_dir, &store_path)
        .expect("restore empty backup");
    drop(store);
    let restored = open_store(&store_path).expect("reopen restored store");
    assert!(!restored.has_active_jit_invoice(&lsp_pubkey, &None, 10_000_000_000, false));
}

#[tokio::test]
async fn test_jit_self_funded_confirmed_channel_can_force_close_and_zero_fee_routes() {
    init_tracing();

    let open_fee = 200_000_000u128; // 2 CKB
    let min_amount = 11_000_000_000u128; // 110 CKB
    let amount = 15_000_000_000u128; // 150 CKB
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-self-funded-fc-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-self-funded-fc-payer").await;
    let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
    let hex_pk = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-self-funded-fc-receiver".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(hex_pk);
                config.jit.max_amount = Some(u128::MAX);
                config.jit.max_open_fee = Some(u64::MAX as u128);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    let (payer_lsp_chan, _) = establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            a_tlc_fee_proportional_millionths: Some(0),
            b_tlc_fee_proportional_millionths: Some(0),
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(invoice.jit_open_fee(), None);

    // Direct 0-fee channel to a JIT_CHANNEL-advertising LSP must succeed with max_fee_amount = 0.
    let res = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(0),
            ..Default::default()
        })
        .await
        .expect("send self-funded payment with max_fee_amount = 0");
    payer.wait_until_success(res.payment_hash).await;
    assert_eq!(fund_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let _ = payer_lsp_chan;

    let channel_id = channel_ids_with_peer(&lsp, receiver.pubkey)[0];
    // Wait for LSP funding tx confirmation on chain.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if lsp
            .get_channel_actor_state(channel_id)
            .funding_tx_confirmed_at
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        lsp.get_channel_actor_state(channel_id)
            .funding_tx_confirmed_at
            .is_some(),
        "LSP channel must be confirmed before force shutdown check"
    );

    // Critical #1 regression: LSP must be able to force-close confirmed pre-broadcast JIT channel without restarting.
    let force_res = call!(lsp.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            crate::fiber::channel::ChannelCommandWithId {
                channel_id,
                command: crate::fiber::channel::ChannelCommand::Shutdown(
                    crate::fiber::channel::ShutdownCommand {
                        close_script: None,
                        fee_rate: Some(ckb_types::core::FeeRate::from_u64(1_000)),
                        force: true,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("lsp alive");
    assert!(
        force_res.is_ok(),
        "LSP must allow force shutdown on confirmed pre-broadcast JIT channel: {force_res:?}"
    );
}

#[tokio::test]
async fn test_jit_ready_channel_omits_open_fee_on_subsequent_invoice() {
    init_tracing();

    let open_fee = 200_000_000u128;
    let min_amount = 1_000_000_000u128;
    let amount = 2_000_000_000u128;
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-ready-omit-fee-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.inbound_cushion = Some(10_000_000_000);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("jit-ready-omit-fee-payer").await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;

    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let first_invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(first_invoice.jit_open_fee(), Some(open_fee));
    let paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(first_invoice.to_string()),
            max_fee_amount: Some(open_fee + 50_000_000),
            ..Default::default()
        })
        .await
        .expect("send first payment");
    payer.wait_until_success(paid.payment_hash).await;

    // Wait until receiver channel is ready with cushion balance.
    let channel_id = channel_ids_with_peer(&receiver, lsp.pubkey)[0];
    wait_channel_ready(&receiver, channel_id).await;
    let second_invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(
        second_invoice.jit_open_fee(),
        None,
        "ready channel with sufficient inbound must omit JitOpenFee"
    );
}

#[test]
fn test_jit_offline_hold_config_validation() {
    use crate::fiber::config::{
        DEFAULT_JIT_OFFLINE_HOLD_SECONDS, DEFAULT_JIT_REGISTRATION_TTL_SECONDS,
        MAX_JIT_OFFLINE_HOLD_SECONDS, MAX_JIT_REGISTRATION_TTL_SECONDS,
    };

    let defaults = FiberConfig::default();
    assert_eq!(
        defaults.jit_offline_hold_seconds(),
        DEFAULT_JIT_OFFLINE_HOLD_SECONDS
    );
    assert_eq!(
        defaults.jit_registration_ttl_seconds(),
        DEFAULT_JIT_REGISTRATION_TTL_SECONDS
    );
    assert!(defaults.validate().is_ok());

    let no_service = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            offline_hold_seconds: Some(30),
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    assert!(no_service
        .validate()
        .unwrap_err()
        .contains("service_enabled"));

    let hold_too_long = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            service_enabled: Some(true),
            offline_hold_seconds: Some(MAX_JIT_OFFLINE_HOLD_SECONDS + 1),
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    assert!(hold_too_long
        .validate()
        .unwrap_err()
        .contains("offline_hold_seconds"));

    let zero_ttl = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            service_enabled: Some(true),
            registration_ttl_seconds: Some(0),
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    assert!(zero_ttl
        .validate()
        .unwrap_err()
        .contains("registration_ttl_seconds"));

    let ttl_too_long = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            service_enabled: Some(true),
            registration_ttl_seconds: Some(MAX_JIT_REGISTRATION_TTL_SECONDS + 1),
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    assert!(ttl_too_long
        .validate()
        .unwrap_err()
        .contains("registration_ttl_seconds"));

    let valid = FiberConfig {
        jit: crate::fiber::config::JitConfig {
            service_enabled: Some(true),
            offline_hold_seconds: Some(60),
            registration_ttl_seconds: Some(3600),
            ..Default::default()
        },
        ..FiberConfig::default()
    };
    assert!(valid.validate().is_ok());
}

async fn setup_offline_hold_lsp_and_payer(
    name: &'static str,
    offline_hold_seconds: u64,
    open_fee: u128,
    min_amount: u128,
    self_funded_reserve: bool,
) -> (NetworkNode, NetworkNode) {
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some(format!("{name}-lsp")))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.inbound_cushion = Some(10_000_000_000);
                config.jit.self_funded_reserve = Some(self_funded_reserve);
                config.jit.offline_hold_seconds = Some(offline_hold_seconds);
                config.jit.registration_ttl_seconds = Some(3600);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name(&format!("{name}-payer")).await;
    payer.connect_to(&mut lsp).await;
    establish_channel_between_nodes(
        &mut payer,
        &mut lsp,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;
    (lsp, payer)
}

async fn disconnect_peer_and_wait(lsp: &mut NetworkNode, peer: crate::fiber::types::Pubkey) {
    lsp.network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::DisconnectPeer(peer, PeerDisconnectReason::Requested, None),
        ))
        .expect("lsp alive");
    lsp.expect_debug_event("JitChannelUnregistered").await;
}

#[tokio::test]
async fn test_jit_offline_hold_opens_channel_on_reconnect() {
    init_tracing();
    let open_fee = 200_000_000u128;
    let min_amount = 1_000_000_000u128;
    let amount = 2_000_000_000u128;
    let (mut lsp, payer) =
        setup_offline_hold_lsp_and_payer("jit-offline-open", 30, open_fee, min_amount, false).await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert!(lsp.store.get_jit_registration(&receiver.pubkey).is_some());

    disconnect_peer_and_wait(&mut lsp, receiver.pubkey).await;

    let paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(open_fee + 50_000_000),
            ..Default::default()
        })
        .await
        .expect("send payment while receiver offline");
    lsp.expect_debug_event("JitOfflinePaymentHeld").await;
    assert!(lsp.store.get_jit_offline_hold(&paid.payment_hash).is_some());
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    payer.wait_until_success(paid.payment_hash).await;
    let channels = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channels.len(), 1);
    assert_eq!(
        wait_for_local_balance(&receiver, channels[0], amount).await,
        amount
    );
    assert!(lsp.store.get_jit_offline_hold(&paid.payment_hash).is_none());
}

#[tokio::test]
async fn test_jit_offline_hold_self_funded_zero_ckb_receiver_reconnects() {
    init_tracing();
    let open_fee = 1_000_000_000u128;
    let min_amount = 12_000_000_000u128;
    let amount = 15_000_000_000u128;
    let (mut lsp, payer) =
        setup_offline_hold_lsp_and_payer("jit-offline-sf", 30, open_fee, min_amount, true).await;
    let (middleware, _fund_calls) = ZeroBalanceWalletMiddleware::new();
    let lsp_pubkey_hex = hex::encode(lsp.pubkey.serialize());
    let mut receiver = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-offline-sf-recv".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(lsp_pubkey_hex);
                config.jit.max_amount = Some(90_000_000_000);
                config.jit.max_open_fee = Some(open_fee);
            })
            .build(),
    )
    .await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(invoice.jit_open_fee(), None);
    disconnect_peer_and_wait(&mut lsp, receiver.pubkey).await;

    let paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(50_000_000),
            ..Default::default()
        })
        .await
        .expect("send self-funded payment while receiver offline");
    lsp.expect_debug_event("JitOfflinePaymentHeld").await;
    assert!(lsp.store.get_jit_offline_hold(&paid.payment_hash).is_some());

    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    payer.wait_until_success(paid.payment_hash).await;
    assert_eq!(channel_ids_with_peer(&receiver, lsp.pubkey).len(), 1);
    assert!(lsp.store.get_jit_offline_hold(&paid.payment_hash).is_none());
}

#[tokio::test]
async fn test_jit_offline_hold_times_out_when_receiver_stays_offline() {
    init_tracing();
    let open_fee = 200_000_000u128;
    let min_amount = 1_000_000_000u128;
    let amount = 2_000_000_000u128;
    let (mut lsp, payer) =
        setup_offline_hold_lsp_and_payer("jit-offline-timeout", 2, open_fee, min_amount, false)
            .await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    disconnect_peer_and_wait(&mut lsp, receiver.pubkey).await;

    let paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(open_fee + 50_000_000),
            ..Default::default()
        })
        .await
        .expect("send payment while receiver offline");
    lsp.expect_debug_event("JitOfflinePaymentHeld").await;
    lsp.expect_debug_event("JitOfflinePaymentTimedOut").await;
    payer.wait_until_failed(paid.payment_hash).await;
    assert!(lsp.store.get_jit_offline_hold(&paid.payment_hash).is_none());
    assert!(channel_ids_with_peer(&receiver, lsp.pubkey).is_empty());
}

#[tokio::test]
async fn test_jit_offline_hold_existing_private_channel_reconnects() {
    init_tracing();
    let open_fee = 200_000_000u128;
    let min_amount = 1_000_000_000u128;
    let amount = 2_000_000_000u128;
    let (mut lsp, payer) =
        setup_offline_hold_lsp_and_payer("jit-offline-existing", 30, open_fee, min_amount, false)
            .await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    // First payment opens a private channel with cushion.
    let first_invoice = new_receiver_jit_invoice(&receiver, amount).await;
    let first_paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(first_invoice.to_string()),
            max_fee_amount: Some(open_fee + 50_000_000),
            ..Default::default()
        })
        .await
        .expect("send first payment");
    payer.wait_until_success(first_paid.payment_hash).await;
    let channel_id = channel_ids_with_peer(&receiver, lsp.pubkey)[0];
    wait_channel_ready(&receiver, channel_id).await;

    // Second invoice uses the existing channel; stop receiver so PeerReconnectBackoff cannot
    // race the payment before it enters offline hold.
    let second_invoice = new_receiver_jit_invoice(&receiver, amount).await;
    assert_eq!(second_invoice.jit_open_fee(), None);
    receiver.stop().await;
    lsp.expect_debug_event("JitChannelUnregistered").await;

    let second_paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(second_invoice.to_string()),
            max_fee_amount: Some(50_000_000),
            ..Default::default()
        })
        .await
        .expect("send second payment while receiver offline");
    lsp.expect_debug_event("JitOfflinePaymentHeld").await;
    let hold = lsp
        .store
        .get_jit_offline_hold(&second_paid.payment_hash)
        .expect("hold persisted");
    assert!(!hold.needs_jit_open);

    receiver.start().await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    payer.wait_until_success(second_paid.payment_hash).await;
    assert_eq!(
        channel_ids_with_peer(&receiver, lsp.pubkey),
        vec![channel_id]
    );
    assert_eq!(
        wait_for_local_balance(&receiver, channel_id, amount * 2).await,
        amount * 2
    );
    assert!(lsp
        .store
        .get_jit_offline_hold(&second_paid.payment_hash)
        .is_none());
}

#[tokio::test]
async fn test_jit_persisted_registration_and_offline_hold_survive_lsp_restart() {
    init_tracing();
    let open_fee = 200_000_000u128;
    let min_amount = 1_000_000_000u128;
    let amount = 2_000_000_000u128;
    let (mut lsp, mut payer) =
        setup_offline_hold_lsp_and_payer("jit-offline-restart", 30, open_fee, min_amount, false)
            .await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    receiver.stop().await;
    lsp.expect_debug_event("JitChannelUnregistered").await;

    // Restart LSP before payment arrives: persisted registration must survive.
    lsp.restart().await;
    payer.connect_to(&mut lsp).await;
    let payer_channel = channel_ids_with_peer(&payer, lsp.pubkey)[0];
    wait_channel_ready(&payer, payer_channel).await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    let paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(open_fee + 50_000_000),
            ..Default::default()
        })
        .await
        .expect("send payment while receiver offline after LSP restart");
    lsp.expect_debug_event("JitOfflinePaymentHeld").await;
    assert!(lsp.store.get_jit_offline_hold(&paid.payment_hash).is_some());

    // Restart LSP again while payment is held: persisted offline hold must survive.
    lsp.restart().await;
    payer.connect_to(&mut lsp).await;
    wait_channel_ready(&payer, payer_channel).await;
    assert!(lsp.store.get_jit_offline_hold(&paid.payment_hash).is_some());

    receiver.start().await;
    lsp.connect_to(&mut receiver).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    payer.wait_until_success(paid.payment_hash).await;
    let channels = channel_ids_with_peer(&receiver, lsp.pubkey);
    assert_eq!(channels.len(), 1);
    assert_eq!(
        wait_for_local_balance(&receiver, channels[0], amount).await,
        amount
    );
    assert!(lsp.store.get_jit_offline_hold(&paid.payment_hash).is_none());
}

#[tokio::test]
async fn test_jit_offline_hold_existing_channel_small_channel_up_preserves_deadline() {
    init_tracing();
    let open_fee = 200_000_000u128;
    let min_amount = 1_000_000_000u128;
    let first_amount = 2_000_000_000u128;
    let (mut lsp, mut payer) =
        setup_offline_hold_lsp_and_payer("jit-offline-small-up", 12, open_fee, min_amount, false)
            .await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    // First payment opens a small private channel.
    let first_invoice = new_receiver_jit_invoice(&receiver, first_amount).await;
    let first_paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(first_invoice.to_string()),
            max_fee_amount: Some(open_fee + 50_000_000),
            ..Default::default()
        })
        .await
        .expect("send first payment");
    payer.wait_until_success(first_paid.payment_hash).await;
    let small_channel_id = channel_ids_with_peer(&receiver, lsp.pubkey)[0];
    wait_channel_ready(&receiver, small_channel_id).await;
    let large_amount = 50_000_000_000u128;

    // Stop receiver and send a payment larger than the small channel can forward.
    let second_invoice = new_receiver_jit_invoice(&receiver, large_amount).await;
    receiver.stop().await;
    lsp.expect_debug_event("JitChannelUnregistered").await;

    let second_paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(second_invoice.to_string()),
            max_fee_amount: Some(open_fee + 500_000_000),
            ..Default::default()
        })
        .await
        .expect("send oversized payment while offline");
    lsp.expect_debug_event("JitOfflinePaymentHeld").await;
    let mut hold = lsp
        .store
        .get_jit_offline_hold(&second_paid.payment_hash)
        .expect("hold persisted");
    let original_deadline_ms = hold.deadline_ms;

    // Simulate an existing-channel offline hold (`needs_jit_open = false`) reloading before the
    // small channel comes back up (Phoenix/LSP2 regression: small channel coming up must NOT clear
    // the persisted offline hold or drop its deadline).
    hold.needs_jit_open = false;
    lsp.store.insert_jit_offline_hold(hold);
    lsp.restart().await;
    payer.connect_to(&mut lsp).await;
    let payer_channel = channel_ids_with_peer(&payer, lsp.pubkey)[0];
    wait_channel_ready(&payer, payer_channel).await;

    // Reconnect without sending JitChannelRegister so only `wake_existing_channel_waits`
    // runs for the small channel (isolating the Phoenix/LSP2 regression from JIT fallback).
    receiver.fiber_config.jit.lsp_pubkey = None;
    receiver.start().await;
    lsp.connect_to(&mut receiver).await;
    wait_channel_ready(&receiver, small_channel_id).await;
    wait_channel_ready(&lsp, small_channel_id).await;

    let after_small_up = lsp
        .store
        .get_jit_offline_hold(&second_paid.payment_hash)
        .expect("small non-forwardable channel coming up must preserve persisted offline hold");
    assert_eq!(after_small_up.deadline_ms, original_deadline_ms);

    let remaining = original_deadline_ms.saturating_sub(crate::now_timestamp_as_millis_u64());
    if remaining > 2_000 {
        tokio::time::sleep(std::time::Duration::from_millis(remaining - 2_000)).await;
    }
    lsp.expect_debug_event("JitOfflinePaymentTimedOut").await;
    payer.wait_until_failed(second_paid.payment_hash).await;
    assert!(lsp
        .store
        .get_jit_offline_hold(&second_paid.payment_hash)
        .is_none());
}

#[tokio::test]
async fn test_jit_offline_hold_non_jit_init_purges_persisted_registration() {
    init_tracing();
    let open_fee = 200_000_000u128;
    let min_amount = 1_000_000_000u128;
    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-offline-optout-lsp".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(open_fee);
                config.jit.min_amount = Some(min_amount);
                config.jit.inbound_cushion = Some(10_000_000_000);
                config.jit.offline_hold_seconds = Some(30);
                config.jit.registration_ttl_seconds = Some(3600);
            })
            .build(),
    )
    .await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;
    assert!(lsp.store.get_jit_registration(&receiver.pubkey).is_some());

    receiver.stop().await;
    lsp.expect_debug_event("JitChannelUnregistered").await;
    // Persisted registration survives disconnect while peer still advertises JIT.
    assert!(lsp.store.get_jit_registration(&receiver.pubkey).is_some());

    // Direct store+restart check: persisted registration for a peer that opts out via non-JIT
    // Init is cleared on reconnect.
    let mut disabled = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-offline-optout-disabled".to_string()))
            .build(),
    )
    .await;
    let now_ms = crate::now_timestamp_as_millis_u64();
    lsp.store
        .insert_jit_registration(fiber_types::PersistedJitPeerRegistrations {
            peer: disabled.pubkey,
            assets: vec![fiber_types::PersistedJitAssetRegistration {
                funding_udt_type_script: None,
                max_amount: u128::MAX,
                open_fee,
                min_amount,
                self_funded_reserve: false,
                receiver_pays_open_fee: false,
                expires_at_ms: now_ms + 60_000,
            }],
            registered_at_ms: now_ms,
            expires_at_ms: now_ms + 60_000,
        });
    lsp.restart().await;
    assert!(lsp.store.get_jit_registration(&disabled.pubkey).is_some());
    disabled.connect_to(&mut lsp).await;
    assert!(
        lsp.store.get_jit_registration(&disabled.pubkey).is_none(),
        "non-JIT Init must purge persisted JIT registration"
    );
}

#[tokio::test]
async fn test_jit_offline_hold_wake_crash_dedup_on_restart() {
    init_tracing();
    let open_fee = 200_000_000u128;
    let min_amount = 1_000_000_000u128;
    let amount = 2_000_000_000u128;
    let (mut lsp, payer) =
        setup_offline_hold_lsp_and_payer("jit-offline-dedup", 30, open_fee, min_amount, false)
            .await;
    let mut receiver = start_jit_receiver(lsp.pubkey).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let invoice = new_receiver_jit_invoice(&receiver, amount).await;
    receiver.stop().await;
    lsp.expect_debug_event("JitChannelUnregistered").await;

    let paid = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(open_fee + 50_000_000),
            ..Default::default()
        })
        .await
        .expect("send payment while offline");
    lsp.expect_debug_event("JitOfflinePaymentHeld").await;
    let hold = lsp
        .store
        .get_jit_offline_hold(&paid.payment_hash)
        .expect("persisted hold");

    // Simulate a crash between `persist_jit()` (queued written) and `delete_jit_offline_hold()`.
    let mut tracking = lsp.store.get_jit_tracking().unwrap_or_default();
    tracking.queued.push(fiber_types::PersistedJitQueue {
        peer: receiver.pubkey,
        payments: vec![paid.payment_hash],
    });
    lsp.store.insert_jit_tracking(tracking);
    lsp.store.insert_jit_offline_hold(hold);

    lsp.restart().await;
    assert!(
        lsp.store.get_jit_offline_hold(&paid.payment_hash).is_some(),
        "restart recovery must re-park orphaned queued payment into a timed offline hold so it is never stranded"
    );
    let tracking = lsp.store.get_jit_tracking().unwrap_or_default();
    assert!(
        !tracking
            .queued
            .iter()
            .any(|q| q.peer == receiver.pubkey && q.payments.contains(&paid.payment_hash)),
        "restart recovery must not leave the re-parked offline hold duplicated in PersistedJit.queued"
    );
}

#[test]
fn test_jit_serves_ckb_false_when_max_funding_zero_and_uppercase_udt_rejected() {
    use crate::fiber::JitChannelConfig;
    let cfg = JitChannelConfig {
        service_enabled: true,
        max_funding: 0,
        ..Default::default()
    };
    assert!(
        !cfg.serves_ckb(),
        "CKB-only JIT LSP with max_funding == 0 must not advertise serves_ckb()"
    );
    let enabled = JitChannelConfig {
        service_enabled: true,
        max_funding: 100_000_000_000,
        ..Default::default()
    };
    assert!(enabled.serves_ckb());

    let uppercase_prefix = fiber_types::UdtScript {
        code_hash: ckb_types::H256::default(),
        hash_type: ckb_types::core::ScriptHashType::Type,
        args: "0Xabcd".to_string(),
    };
    assert!(
        crate::fiber::config::udt_script_to_exact_packed_script(&uppercase_prefix).is_err(),
        "0X prefix must be rejected to match lowercase runtime whitelist regex"
    );
    let uppercase_digits = fiber_types::UdtScript {
        code_hash: ckb_types::H256::default(),
        hash_type: ckb_types::core::ScriptHashType::Type,
        args: "0xABcd".to_string(),
    };
    assert!(
        crate::fiber::config::udt_script_to_exact_packed_script(&uppercase_digits).is_err(),
        "uppercase hex digits must be rejected to match lowercase runtime whitelist regex"
    );
    let lowercase = fiber_types::UdtScript {
        code_hash: ckb_types::H256::default(),
        hash_type: ckb_types::core::ScriptHashType::Type,
        args: "0xabcd".to_string(),
    };
    assert!(crate::fiber::config::udt_script_to_exact_packed_script(&lowercase).is_ok());
}

#[tokio::test]
async fn test_jit_new_invoice_allows_ready_channel_offline_and_rejects_above_max_amount() {
    let mut lsp = start_jit_lsp().await;
    let max_amount = 5_000_000_000u128;
    let mut receiver = start_jit_receiver_with_cap(lsp.pubkey, Some(max_amount)).await;
    receiver.connect_to(&mut lsp).await;
    wait_jit_registration(&mut receiver, &mut lsp).await;

    let rpc = InvoiceRpcServerImpl::new(
        receiver.store.clone(),
        Some(receiver.network_actor.clone()),
        Some(receiver.fiber_config.clone()),
    );
    let too_big = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: max_amount + 1,
            currency: Currency::Fibd.into(),
            ..Default::default()
        })
        .await;
    assert!(
        too_big.is_err(),
        "new_invoice must reject amount above receiver jit.max_amount"
    );

    // Seed a valid active JIT invoice so classify_jit_open auto-accepts the open,
    // wait for ChannelReady, disconnect LSP so lsp_terms is cleared, and verify
    // new_invoice still succeeds via has_ready_channel.
    let _active_inv = new_receiver_jit_invoice(&receiver, 2_000_000_000).await;
    let open_msg = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: receiver.pubkey,
                public: false,
                one_way: false,
                shutdown_script: None,
                funding_amount: MIN_RESERVED_CKB + 3_000_000_000,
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
            rpc_reply,
        ))
    };
    call!(lsp.network_actor, open_msg)
        .expect("lsp alive")
        .expect("open channel");
    let ch_id = receiver
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(pubkey, channel_id) if *pubkey == lsp.pubkey => {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    receiver
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelReady(pubkey, id, _)
                    if *pubkey == lsp.pubkey && *id == ch_id
            )
        })
        .await;
    let tlc_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !receiver
        .get_channel_actor_state(ch_id)
        .remote_tlc_info
        .as_ref()
        .is_some_and(|i| i.enabled)
    {
        assert!(
            tokio::time::Instant::now() < tlc_deadline,
            "expected remote_tlc_info.enabled after ChannelReady"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = ractor::call!(lsp.network_actor, |reply| {
        NetworkActorMessage::new_command(
            crate::fiber::network::PublicNetworkCommand::DisconnectPeer(
                receiver.pubkey,
                crate::fiber::network::PeerDisconnectReason::Requested,
                Some(reply),
            ),
        )
    });
    wait_for_peer_disconnect(&mut receiver, lsp.pubkey).await;
    let offline_inv = rpc
        .public_handler()
        .new_invoice(NewInvoiceParams {
            amount: 1_000_000_000,
            currency: Currency::Fibd.into(),
            ..Default::default()
        })
        .await
        .expect("new_invoice must succeed while disconnected when has_ready_channel is true");
    let decoded = offline_inv
        .invoice_address
        .parse::<CkbInvoice>()
        .expect("decode offline invoice");
    assert_eq!(decoded.jit_open_fee(), None);
}

#[tokio::test]
async fn test_pre_broadcast_unscoped_preimage_does_not_authorize_broadcast() {
    let lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-unscoped-preimage".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(200_000_000);
                config.jit.min_amount = Some(11_000_000_000);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;

    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let channel_id = gen_rand_sha256_hash();
    let peer = gen_rand_fiber_public_key();
    // Seed an unscoped preimage (e.g., from an unrelated payment sharing payment_hash).
    lsp.store.insert_preimage(payment_hash, preimage);
    lsp.store
        .insert_pre_broadcast_jit(fiber_types::PersistedPreBroadcastJit {
            channel_id,
            peer,
            payment_hash,
            reserve_ckb: 10_000_000_000,
            broadcast_authorized: false,
            broadcast_started: false,
            open_fee_carve_out: 0,
        });

    lsp.network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::PreBroadcastJitTimeout(channel_id, payment_hash),
        ))
        .expect("send PreBroadcastJitTimeout");
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert!(
        lsp.store.get_pre_broadcast_jit(&channel_id).is_none(),
        "unscoped global preimage must not authorize broadcast; timeout must abandon the channel"
    );
}

#[tokio::test]
async fn test_pre_broadcast_timeout_fails_inflight_attempt_for_abandoned_channel() {
    use crate::fiber::payment::{PaymentSession, PaymentSessionExt};
    use fiber_types::{Attempt, AttemptStatus, PaymentStatus, SessionRoute, SessionRouteNode};

    let lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("jit-timeout-fails-attempt".to_string()))
            .fiber_config_updater(|config| {
                config.jit.service_enabled = Some(true);
                config.jit.max_funding = Some(HUGE_CKB_AMOUNT);
                config.jit.open_fee = Some(200_000_000);
                config.jit.min_amount = Some(11_000_000_000);
                config.jit.self_funded_reserve = Some(true);
                config.tlc_min_value = Some(500);
            })
            .build(),
    )
    .await;

    let channel_id = gen_rand_sha256_hash();
    let payment_hash = gen_rand_sha256_hash();
    let peer = gen_rand_fiber_public_key();
    let outpoint = ckb_types::packed::OutPoint::new(channel_id.into(), 0);
    let req = crate::fiber::payment::SendPaymentDataBuilder::new(peer, 1_000_000, payment_hash)
        .max_fee_amount(Some(500_000))
        .build()
        .expect("build payment request");
    let mut session = PaymentSession::new_session(&lsp.store, req, 3);
    session.status = PaymentStatus::Inflight;
    lsp.store.insert_payment_session(session);
    lsp.store.insert_attempt(Attempt {
        id: 1,
        try_limit: 3,
        tried_times: 0,
        hash: payment_hash,
        status: AttemptStatus::Inflight,
        payment_hash,
        route: SessionRoute {
            nodes: vec![SessionRouteNode {
                pubkey: lsp.pubkey,
                channel_outpoint: outpoint,
                amount: 1_000_000,
            }],
        },
        route_hops: Vec::new(),
        session_key: [1u8; 32],
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: None,
        upstream_tlc_key: None,
    });
    lsp.store
        .insert_pre_broadcast_jit(fiber_types::PersistedPreBroadcastJit {
            channel_id,
            peer,
            payment_hash,
            reserve_ckb: 10_000_000_000,
            broadcast_authorized: false,
            broadcast_started: false,
            open_fee_carve_out: 0,
        });

    lsp.network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::PreBroadcastJitTimeout(channel_id, payment_hash),
        ))
        .expect("send PreBroadcastJitTimeout");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let session = lsp
            .store
            .get_payment_session(payment_hash)
            .expect("session exists");
        if session.effective_status(&lsp.store) == PaymentStatus::Failed {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "abandoning pre-broadcast channel must fail its Inflight attempt so effective_status becomes Failed"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let attempt = lsp.store.get_attempts(payment_hash).remove(0);
    assert_eq!(attempt.status, AttemptStatus::Failed);
}

#[tokio::test]
async fn test_reserved_jit_channel_stopped_evicts_reservation() {
    let mut lsp = start_jit_lsp().await;
    let channel_id = gen_rand_sha256_hash();
    let payment_hash = gen_rand_sha256_hash();
    let peer = gen_rand_fiber_public_key();
    let upstream_channel_id = gen_rand_sha256_hash();
    let mut upstream_ch =
        <crate::fiber::channel::ChannelActorState as crate::store::sample::StoreSample>::samples(1)
            .pop()
            .expect("sample channel");
    upstream_ch.id = upstream_channel_id;
    upstream_ch.local_pubkey = lsp.pubkey;
    upstream_ch.remote_pubkey = gen_rand_fiber_public_key();
    upstream_ch
        .tlc_state
        .received_tlcs
        .tlcs
        .push(fiber_types::TlcInfo {
            status: fiber_types::TlcStatus::Inbound(fiber_types::InboundTlcStatus::Committed),
            tlc_id: fiber_types::TLCId::Received(0),
            amount: 1_000_000,
            payment_hash,
            total_amount: None,
            payment_secret: None,
            attempt_id: None,
            expiry: u64::MAX,
            hash_algorithm: fiber_types::HashAlgorithm::Sha256,
            onion_packet: None,
            shared_secret: [0u8; 32],
            is_trampoline_hop: true,
            created_at: fiber_types::CommitmentNumbers::default(),
            removed_reason: None,
            forwarding_tlc: None,
            removed_confirmed_at: None,
            applied_flags: fiber_types::AppliedFlags::empty(),
            upstream_tlc_key: None,
        });
    lsp.store.insert_channel_actor_state_for_test(upstream_ch);
    let mut ch =
        <crate::fiber::channel::ChannelActorState as crate::store::sample::StoreSample>::samples(1)
            .pop()
            .expect("sample channel");
    ch.id = channel_id;
    ch.local_pubkey = lsp.pubkey;
    ch.remote_pubkey = peer;
    ch.state = fiber_types::ChannelState::ChannelReady;
    lsp.store.insert_channel_actor_state_for_test(ch);
    let mut req = crate::fiber::payment::SendPaymentDataBuilder::new(peer, 1_000_000, payment_hash)
        .max_fee_amount(Some(500_000))
        .build()
        .expect("build payment request");
    req.trampoline_context = Some(fiber_types::TrampolineContext {
        previous_tlcs: vec![fiber_types::PrevTlcInfo {
            prev_channel_id: upstream_channel_id,
            prev_tlc_id: 0,
            shared_secret: Some([0u8; 32]),
            forwarding_fee: 0,
        }],
        remaining_trampoline_onion: Vec::new(),
        hash_algorithm: fiber_types::HashAlgorithm::Sha256,
        max_outgoing_tlc_expiry: None,
    });
    use crate::fiber::payment::PaymentSessionExt;
    let mut session = crate::fiber::payment::PaymentSession::new_session(&lsp.store, req, 3);
    session.status = fiber_types::PaymentStatus::Inflight;
    lsp.store.insert_payment_session(session);
    lsp.store.insert_jit_tracking(fiber_types::PersistedJit {
        opens: Vec::new(),
        queued: Vec::new(),
        reserved: vec![fiber_types::PersistedJitReservation {
            peer,
            channel_id,
            payment_hash,
        }],
        sponsored_opens: Vec::new(),
        sponsored_total_ckb: 0,
        carve_outs: Vec::new(),
    });
    lsp.restart().await;
    // Verify the reservation actually survived restart before testing eviction.
    assert!(lsp
        .store
        .get_jit_tracking()
        .is_some_and(|t| t.reserved.iter().any(|r| r.channel_id == channel_id)));
    // Simulate a reserved channel stopping after ChannelReady.
    lsp.network_actor
        .send_message(NetworkActorMessage::new_event(
            crate::fiber::FiberActorEvent::ChannelActorStopped(
                channel_id,
                crate::fiber::channel::StopReason::Closed,
            ),
        ))
        .expect("send ChannelActorStopped");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let tracking = lsp.store.get_jit_tracking().unwrap_or_default();
        if tracking.reserved.iter().all(|r| r.channel_id != channel_id) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "stopped reserved JIT channel must be evicted from PersistedJit.reserved"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn test_jit_queued_payment_failed_when_peer_disables_jit() {
    use crate::fiber::payment::PaymentSessionExt;

    let mut lsp = start_jit_lsp().await;
    let mut non_jit_peer = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("non-jit-peer".to_string()))
            .build(),
    )
    .await;
    assert!(!non_jit_peer
        .fiber_config
        .gen_node_features()
        .supports_jit_channel());
    let payment_hash = gen_rand_sha256_hash();
    let upstream_channel_id = gen_rand_sha256_hash();
    let mut upstream_ch =
        <crate::fiber::channel::ChannelActorState as crate::store::sample::StoreSample>::samples(1)
            .pop()
            .expect("sample channel");
    upstream_ch.id = upstream_channel_id;
    upstream_ch.local_pubkey = lsp.pubkey;
    upstream_ch.remote_pubkey = gen_rand_fiber_public_key();
    upstream_ch
        .tlc_state
        .received_tlcs
        .tlcs
        .push(fiber_types::TlcInfo {
            status: fiber_types::TlcStatus::Inbound(fiber_types::InboundTlcStatus::Committed),
            tlc_id: fiber_types::TLCId::Received(0),
            amount: 1_000_000,
            payment_hash,
            total_amount: None,
            payment_secret: None,
            attempt_id: None,
            expiry: u64::MAX,
            hash_algorithm: fiber_types::HashAlgorithm::Sha256,
            onion_packet: None,
            shared_secret: [0u8; 32],
            is_trampoline_hop: true,
            created_at: fiber_types::CommitmentNumbers::default(),
            removed_reason: None,
            forwarding_tlc: None,
            removed_confirmed_at: None,
            applied_flags: fiber_types::AppliedFlags::empty(),
            upstream_tlc_key: None,
        });
    lsp.store.insert_channel_actor_state(upstream_ch);
    let mut req = crate::fiber::payment::SendPaymentDataBuilder::new(
        non_jit_peer.pubkey,
        1_000_000,
        payment_hash,
    )
    .max_fee_amount(Some(500_000))
    .build()
    .expect("build payment request");
    req.trampoline_context = Some(fiber_types::TrampolineContext {
        previous_tlcs: vec![fiber_types::PrevTlcInfo {
            prev_channel_id: upstream_channel_id,
            prev_tlc_id: 0,
            shared_secret: Some([0u8; 32]),
            forwarding_fee: 0,
        }],
        remaining_trampoline_onion: Vec::new(),
        hash_algorithm: fiber_types::HashAlgorithm::Sha256,
        max_outgoing_tlc_expiry: None,
    });
    let mut session = crate::fiber::payment::PaymentSession::new_session(&lsp.store, req, 3);
    session.status = fiber_types::PaymentStatus::Created;
    lsp.store.insert_payment_session(session);
    lsp.store.insert_jit_tracking(fiber_types::PersistedJit {
        opens: Vec::new(),
        queued: vec![fiber_types::PersistedJitQueue {
            peer: non_jit_peer.pubkey,
            payments: vec![payment_hash],
        }],
        reserved: Vec::new(),
        sponsored_opens: Vec::new(),
        sponsored_total_ckb: 0,
        carve_outs: Vec::new(),
    });
    lsp.restart().await;
    non_jit_peer.connect_to(&mut lsp).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if lsp
            .store
            .get_payment_session(payment_hash)
            .is_some_and(|s| s.status == fiber_types::PaymentStatus::Failed)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "queued JIT payment must fail when peer connects without JIT_CHANNEL feature"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
