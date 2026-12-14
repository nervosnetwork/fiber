#![cfg(not(target_arch = "wasm32"))]

use std::process::{Command, Output};

use fiber_dst::{HardeningProbe, RandomFaultPolicy, Scenario};

fn check_output(output: &Output, case: &str, seed: &str) {
    assert!(
        output.status.success(),
        "{case} seed {seed} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
}

// The test executable is also a child process for fixed scenarios, so we can
// compare traces across process boundaries without exposing fixtures in the CLI.
#[test]
#[ignore = "subprocess worker for the replay tests"]
fn emit_fixture_trace() {
    use std::{env, fs};

    let Ok(case) = env::var("FIBER_DST_FIXTURE") else {
        return;
    };
    let seed = env::var("FIBER_DST_SEED")
        .expect("fixture seed")
        .parse()
        .expect("numeric seed");
    let path = env::var_os("FIBER_DST_TRACE").expect("trace path");
    let scenario = match case.as_str() {
        "watchtower-settlement" => Scenario::WatchtowerSettlement,
        "watchtower-superseded" => Scenario::WatchtowerSuperseded,
        "crash-before-ack" => Scenario::CrashBeforeAck,
        "two-node-faults" => Scenario::TwoNodeFaults,
        "swarm" => Scenario::Swarm,
        "faults" => Scenario::Faults,
        "multihop" => Scenario::Multihop,
        "mpp" => Scenario::Mpp,
        "funding-abort-recovery" => Scenario::FundingAbortRecovery,
        "funding-signature-replay" => Scenario::FundingSignatureReplay,
        "parallel-funding" => Scenario::ParallelFunding { mixed: false },
        "channel-id-rewrite-sync" => Scenario::ChannelIdRewrite {
            after_commit: false,
        },
        "channel-id-rewrite-crash" => Scenario::ChannelIdRewrite { after_commit: true },
        "parallel-funding-cleanup" => Scenario::ParallelFundingCleanup,
        "parallel-funding-abort" => Scenario::ParallelFunding { mixed: true },
        "lsp-offline-delivery" => Scenario::LspOfflineDelivery,
        "lsp-signer-faults" => Scenario::LspSignerFaults,
        "single-path-double-pay" => Scenario::SinglePathDoublePay,
        "lsp-signer-adversarial" => Scenario::LspSignerAdversarial,
        "force-close-adversarial" => Scenario::ForceCloseAdversarial,
        "udt-multihop" => Scenario::UdtMultihop,
        "liveness-hang-auto-force-close" => Scenario::LivenessHangAndAutoForceClose,
        "sdk-permanent-refusal-escape" => Scenario::SdkPermanentRefusalAndEscape,
        "shutdown-escalation-race" => Scenario::ShutdownEscalationAndRace,
        "peer-protocol-dos-flood" => Scenario::PeerProtocolDosAndFlood,
        "lsp-rpc-buffer-dos" => Scenario::LspRpcAndBufferDos,
        "byzantine-stale-tamper" => Scenario::ByzantineStaleAndTamper,
        "adversarial-exhaustion-races" => Scenario::AdversarialExhaustionAndRaces,
        "lsp-adversarial-exhaustion" => Scenario::LspAdversarialExhaustion,
        "protocol-state-machine-fuzz" => Scenario::ProtocolStateMachineFuzz,
        "hardening-split-write-hold-crash" => {
            Scenario::HardeningProbe(HardeningProbe::SplitWriteHoldCrash)
        }
        "hardening-offer-collision-watchtower" => {
            Scenario::HardeningProbe(HardeningProbe::OfferCollisionWatchtower)
        }
        "hardening-manual-accept-default-ttl" => {
            Scenario::HardeningProbe(HardeningProbe::ManualAcceptDefaultTtl)
        }
        "hardening-offline-syncing-no-false-close" => {
            Scenario::HardeningProbe(HardeningProbe::OfflineSyncingDisconnectNoFalseForceClose)
        }
        "hardening-same-number-resign-deadline" => {
            Scenario::HardeningProbe(HardeningProbe::SameNumberResignPreservesDeadline)
        }
        "hardening-finalized-hosted-tenant-idle" => {
            Scenario::HardeningProbe(HardeningProbe::FinalizedForceCloseHostedTenantIdle)
        }
        "subsystem-suite" => Scenario::SubsystemSuite,
        "lsp-cross-tenant-delivery-isolation" => Scenario::LspCrossTenantDeliveryIsolation,
        "lsp-active-tenant-lru-eviction" => Scenario::LspActiveTenantLruEviction,
        "rpc-watchtower-notify-spoofing" => Scenario::RpcWatchtowerNotifySpoofing,
        other if other.starts_with("legacy-random:") => {
            let parts: Vec<_> = other.split(':').collect();
            assert_eq!(parts.len(), 4, "invalid legacy-random fixture {other}");
            let payments = parts[1].parse().expect("legacy-random payments");
            let phases = parts[2].parse().expect("legacy-random phases");
            let fault_policy = match parts[3] {
                "windows" => RandomFaultPolicy::Windows,
                "continuous" => RandomFaultPolicy::Continuous,
                "payments" => RandomFaultPolicy::Payments,
                p => panic!("unknown fault policy {p}"),
            };
            Scenario::Random {
                payments,
                phases,
                fault_policy,
                lsp: false,
            }
        }
        _ => panic!("unknown replay fixture {case}"),
    };
    let trace = fiber_dst::run(scenario, seed).expect("run replay fixture");
    fs::write(path, trace.join("\n")).expect("write fixture trace");
}

fn run_fixture(case: &str, seed: &str) -> String {
    let directory = tempfile::tempdir().expect("fixture trace directory");
    let path = directory.path().join("trace");
    let output = Command::new(std::env::current_exe().expect("locate replay test executable"))
        .args(["--ignored", "--exact", "emit_fixture_trace"])
        .env("FIBER_DST_FIXTURE", case)
        .env("FIBER_DST_SEED", seed)
        .env("FIBER_DST_TRACE", &path)
        .env_remove("RUST_LOG")
        .output()
        .expect("start replay fixture");
    check_output(&output, case, seed);
    std::fs::read_to_string(path).expect("read fixture trace")
}

fn run_legacy_random(seed: &str, payments: usize, phases: usize, policy: &str) -> String {
    run_fixture(&format!("legacy-random:{payments}:{phases}:{policy}"), seed)
}

fn run_random(seed: &str, extra: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_fiber-dst"))
        .args(["random", seed])
        .args(extra)
        .env_remove("RUST_LOG")
        .output()
        .expect("start Fiber DST");
    check_output(&output, "random", seed);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).lines().next(),
        Some(format!("fiber-dst random {seed} {}", extra.join(" ")).as_str())
    );
    String::from_utf8(output.stdout).expect("UTF-8 trace")
}

#[test]
fn continuous_chaos_replays_funding_and_relay_crashes_peer_faults_and_force_close() {
    let trace = run_legacy_random("4", 32, 5, "continuous");
    for marker in [
        "chaos startup starts",
        "chaos hit FundingPersisted",
        "relay=true",
        "chaos end blackhole hit=true",
        "chaos end adv-delay-ooo hit=true",
        "set node A clock skew=",
        "step virtual Unix clock backward by 2000ms",
        "continuous workload drained",
        "chaos force close confirmed both sides",
        "watchtower mailbox stalled",
        "Watchtower get_transactions Offline",
        "Watchtower send_transaction Timeout",
        "watchtowers completed settlement",
        "watchtower settled in-flight TLC",
        "watchtower mode BuiltIn",
        "random reconciled workload=32",
        "recovery_probes=4",
    ] {
        assert!(trace.contains(marker), "missing chaos milestone {marker}");
    }
    assert_eq!(trace, run_legacy_random("4", 32, 5, "continuous"));
}

#[test]
fn random_replays_startup_funding_and_repeated_workload() {
    let trace = run_legacy_random("1", 32, 5, "windows");
    for marker in [
        "random topology",
        "random startup hit TCP Dial",
        "random startup recovered",
        "random funding core starts",
        "random MPP baseline drained",
        "random multihop baseline drained",
        "random funding expansion starts",
        "random wave 5/5 orders=6",
        "watchtower mode External",
        "external watchtower settled while",
        "random reconciled workload=32",
        "recovery_probes=4",
    ] {
        assert!(trace.contains(marker), "missing random milestone {marker}");
    }
    assert_eq!(trace.matches("ckb_fault=true").count(), 2);
    assert_eq!(trace.matches("swarm audit").count(), 40);
    assert!(trace.contains("faults_during_payment=true"));
    let replay = run_legacy_random("1", 32, 5, "windows");
    assert_eq!(trace, replay);
}

#[test]
fn seeded_random_wave_replays_a_long_peer_delay() {
    let trace = run_legacy_random("2", 12, 3, "windows");
    assert!(
        trace
            .lines()
            .any(|line| line.contains("delaying peer frame to A AddTlc ")
                && line.ends_with(" 5700ms"))
    );
    assert!(trace.contains("swarm end delay-frame hit=true"));
    assert!(trace.contains("random reconciled workload=12 successful=12"));
    assert_eq!(trace, run_legacy_random("2", 12, 3, "windows"));
}

#[test]
fn crash_before_commitment_ack_replays_across_processes() {
    let trace = run_fixture("crash-before-ack", "42");
    assert!(trace.contains("before ACK"));
    assert!(trace.contains("B start 2"));
    assert!(trace.contains("cache and disk agree after ACK recovery"));
    assert_eq!(trace.matches(" Success ").count(), 2);
    assert_eq!(trace, run_fixture("crash-before-ack", "42"));
}

#[test]
fn two_node_faults_replay_across_processes() {
    let seed = "1729";
    let trace = run_fixture("two-node-faults", seed);
    assert!(trace.contains(" SQLite ") || trace.contains(" TCP ") || trace.contains(" CKB "));
    assert_eq!(trace.matches(" channel mailbox backlog=4 ").count(), 2);
    assert_eq!(trace.matches(" settled ").count(), 9);
    assert_eq!(trace, run_fixture("two-node-faults", seed));
}

#[test]
fn swarm_reconciles_bidirectional_mpp_and_multihop_across_processes() {
    let seed = "42";
    let trace = run_fixture("swarm", seed);
    for direction in ["A->D", "D->A"] {
        assert!(trace.lines().any(|line| {
            line.contains(&format!("swarm audit Mpp {direction}"))
                && line.contains("status=Some(Success) shards=2")
        }));
    }
    for direction in ["B->C", "C->B"] {
        assert!(trace.lines().any(|line| {
            line.contains(&format!("swarm audit Multihop {direction}"))
                && line.contains("status=Some(Success) shards=1")
        }));
    }
    assert!(trace.contains("faults_during_payment=true"));
    assert!(trace.contains("swarm repair"));
    assert!(trace
        .lines()
        .any(|line| { line.contains("swarm heal mailbox") && !line.ends_with("hits=0") }));
    assert!(trace.contains("B start 2"));
    assert_eq!(trace.matches("swarm audit").count(), 18);
    assert!(trace.contains("swarm reconciled all payments"));
    let replay = run_fixture("swarm", seed);
    assert_eq!(trace, replay);
}

#[test]
fn each_fault_hits_and_recovers() {
    let trace = run_fixture("faults", "42");
    for marker in [
        "CKB Actor",
        "CKB Client get_block_timestamp Slow",
        "CKB Client get_shutdown_tx Timeout",
        "SQLite fault WriteIo stopped Fiber",
        "SQLite fault DiskFull stopped Fiber",
        "SQLite fault SyncIo stopped Fiber",
        "hit TCP Dial",
        "hit TCP Read",
        "hit TCP Write",
        "bounded TCP writer queue full",
        "A delaying peer frame to B AddTlc ",
        "long peer frame delay kept payment",
        "B channel mailbox backlog=4 pending replies; local network and A channel responded",
        "B channel mailbox recovered",
    ] {
        assert!(trace.contains(marker), "missing fault receipt {marker}");
    }
    assert!(
        trace
            .lines()
            .any(|line| line.contains("delaying peer frame to B AddTlc ")
                && line.ends_with(" 7000ms"))
    );
    assert_eq!(trace, run_fixture("faults", "42"));
}

#[test]
fn multihop_replays_durable_relay_fulfillment() {
    let trace = run_fixture("multihop", "42");
    assert!(trace.contains("B persisted downstream fulfillment before relay"));
    assert!(trace.contains("relay_fee=100"));
    assert_eq!(trace, run_fixture("multihop", "42"));
}

#[test]
fn mpp_replays_across_two_paths_after_crash() {
    let trace = run_fixture("mpp", "42");
    assert!(trace.contains("C paused one MPP path"));
    assert!(trace.contains("MPP settled"));
    assert_eq!(trace, run_fixture("mpp", "42"));
}

#[test]
fn funding_reconnect_replays_saved_signatures_before_ready() {
    let case = "funding-signature-replay";
    let trace = run_fixture(case, "42");
    let dropped = trace
        .lines()
        .find(|line| line.contains("A dropped peer frame from B TxSignatures "))
        .expect("the final signatures were lost before A processed them");
    let (_, after_restart) = trace.split_once("A start 2").expect("A restarted");
    let (before_ready, _) = after_restart
        .split_once("A receive from B ChannelReadyV2 ")
        .expect("B replayed ChannelReady");
    let replayed = before_ready
        .lines()
        .find(|line| line.contains("A receive from B TxSignatures "))
        .expect("B replayed its signatures before ChannelReady");
    assert_eq!(
        dropped.split_whitespace().last(),
        replayed.split_whitespace().last()
    );
    assert!(trace.contains("funding signature replay recovered"));
    assert!(trace.contains(" Success "));
    assert_eq!(trace, run_fixture(case, "42"));
}

#[test]
fn fully_aborted_funding_is_verified_and_retried() {
    let trace = run_fixture("funding-abort-recovery", "42");
    for marker in [
        "dropped one funding frame",
        "funding fully aborted",
        "retry fully aborted funding",
        "funding abort retry recovered",
    ] {
        assert!(
            trace.contains(marker),
            "missing funding abort marker {marker}"
        );
    }
    assert_eq!(trace.matches(" funding aborted ").count(), 2);
    assert_eq!(trace, run_fixture("funding-abort-recovery", "42"));
}

#[test]
fn tx_abort_while_syncing_cleans_up_funding_and_allows_retry() {
    let trace = run_legacy_random("9", 12, 3, "continuous");
    let local_channel =
        "Hash256(0xc458b15c4f3600c12622eb792668323094f149f8cd82c7b856e3c4bd0281e97c)";
    let remote_channel =
        "Hash256(0x05bffc551d6e6bd4350aabe1a16b3d2f2076a97278fe231cc2b336733ec06f5f)";
    assert!(trace.contains("chaos hit FundingPersisted"));
    let mut remaining = trace.as_str();
    for marker in [
        format!("C funding aborted {local_channel}"),
        "D receive from C TxAbort ".to_owned(),
        format!("D funding aborted {remote_channel}"),
        format!("funding fully aborted C-D channel={remote_channel} with no chain residue"),
        format!("retry fully aborted funding C-D channel={remote_channel}"),
        "C receive from D TxAbort ".to_owned(),
    ] {
        (_, remaining) = remaining
            .split_once(&marker)
            .unwrap_or_else(|| panic!("missing or out-of-order funding abort marker {marker}"));
    }
    let retry = remaining;
    assert!(retry.lines().any(|line| {
        line.contains("opened V2 channel C-D ")
            && !line.contains(local_channel)
            && !line.contains(remote_channel)
    }));
    assert!(retry.contains("random reconciled workload=12"));
    assert_eq!(trace, run_legacy_random("9", 12, 3, "continuous"));
}

#[test]
fn random_workload_reconciles_a_force_close_then_retries_the_onchain_tlc() {
    let trace = run_legacy_random("1", 32, 5, "continuous");
    for marker in [
        "set node A clock skew=-25000ms",
        "step virtual Unix clock backward by 2000ms",
        "watchtower mode External",
        "chaos force close confirmed both sides",
        "external watchtower RPC create_preimage failed during partition",
        "external watchtower RPC & SQLite recovery verified with preimage",
        "watchtower settled in-flight TLC",
        "random reconciled workload=32",
        "recovery_probes=4",
    ] {
        assert!(trace.contains(marker), "missing milestone {marker}");
    }
    assert_eq!(trace, run_legacy_random("1", 32, 5, "continuous"));
}

#[test]
fn random_workload_reconciles_excluded_unapplied_tlc_removal_on_force_close() {
    let trace = run_legacy_random("9", 12, 3, "continuous");
    for marker in [
        "set node A clock skew=-25000ms",
        "step virtual Unix clock backward by 2000ms",
        "swarm audited excluded TLC fulfill",
        "watchtower mode External",
        "chaos force close confirmed both sides",
        "external watchtower RPC create_preimage failed during partition",
        "external watchtower RPC & SQLite recovery verified with preimage",
        "watchtower settled in-flight TLC",
        "random reconciled workload=12",
        "recovery_probes=4",
    ] {
        assert!(trace.contains(marker), "missing milestone {marker}");
    }
    assert_eq!(trace, run_legacy_random("9", 12, 3, "continuous"));
}

#[test]
fn parallel_funding_opens_six_channels_and_probes_each() {
    let trace = run_fixture("parallel-funding", "42");
    assert!(trace.contains("parallel funding overlap=6"));
    assert!(trace.contains("parallel funding reconciled attempts=6 online=6 aborted=0 probes=6"));
    assert_eq!(trace, run_fixture("parallel-funding", "42"));
}

#[test]
fn parallel_funding_abort_is_isolated_from_healthy_siblings() {
    let trace = run_fixture("parallel-funding-abort", "42");
    assert!(trace.contains("waiting before sibling offers"));
    assert!(trace.contains("parallel funding overlap=4"));
    assert!(trace.contains("pending with online siblings"));
    assert!(trace.contains("parallel funding one-sided abort"));
    assert!(trace.contains("parallel funding reconciled attempts=4 online=3 aborted=1 probes=3"));
    assert_eq!(trace, run_fixture("parallel-funding-abort", "42"));
}

#[test]
fn interrupted_channel_id_rewrite_is_atomic_and_recovers() {
    for case in ["channel-id-rewrite-sync", "channel-id-rewrite-crash"] {
        let trace = run_fixture(case, "42");
        assert!(trace.contains("ID rewrite after_commit="));
        assert!(trace.contains("ID rewrite recovered"));
        assert_eq!(trace, run_fixture(case, "42"));
    }
}

#[test]
fn interrupted_abort_cleanup_preserves_online_siblings() {
    let trace = run_fixture("parallel-funding-cleanup", "42");
    assert!(trace.contains("funding cleanup SQLite error"));
    assert!(trace.contains("parallel funding reconciled attempts=4 online=3 aborted=1 probes=3"));
    assert_eq!(trace, run_fixture("parallel-funding-cleanup", "42"));
}

#[test]
fn mpp_first_hop_rejection_leaves_no_undispatched_attempt() {
    let trace = run_legacy_random("11", 12, 3, "payments");
    let payment = "0xe064db40b32868a8cf068356ab4f308d53b5bcf7f3940fc8aedba33f73280a9a";
    let audit = trace
        .lines()
        .find(|line| line.contains("swarm audit Mpp E->C") && line.contains(payment))
        .expect("audit the MPP whose first hop rejected its first shard");
    assert!(
        audit.contains("status=Some(Failed) shards=0 delivered=0 fee=0 attempts=2"),
        "{audit}"
    );
    assert!(trace.contains("random reconciled workload=12"));
    assert_eq!(trace, run_legacy_random("11", 12, 3, "payments"));
}

#[test]
fn receiver_restart_expires_an_incomplete_mpp_hold() {
    let trace = run_legacy_random("5", 128, 8, "windows");
    let payment = "0x7aaaf4e8911dedc814472d2140c3c9fbb93cba957c24542a460565e44b8aa934";
    let shard_received = trace
        .lines()
        .find(|line| line.contains("A receive from E AddTlc") && line.contains(payment))
        .expect("receiver gets the MPP shard before crashing");
    let (_, after_receive) = trace
        .split_once(shard_received)
        .expect("trace after receipt");
    let (_, after_crash) = after_receive
        .split_once(" crash A\n")
        .expect("receiver crashes");
    let (_, after_restart) = after_crash
        .split_once(" restart A\n")
        .expect("receiver restarts");
    let audit = after_restart
        .lines()
        .find(|line| line.contains("swarm audit Mpp C->A") && line.contains(payment))
        .expect("audit the interrupted MPP after both hops drain");
    assert!(
        audit.contains("status=Some(Failed) shards=0 delivered=0"),
        "{audit}"
    );
    assert!(trace.contains("random reconciled workload=128"));
    assert_eq!(trace, run_legacy_random("5", 128, 8, "windows"));
}

#[test]
fn random_payment_chaos_replays_a_targeted_sqlite_write_error() {
    let trace = run_legacy_random("1", 12, 3, "payments");
    let mut remaining = trace.as_str();
    for marker in [
        "chaos arm sqlite-batch-invoice-status E WriteIo",
        "E SQLite fault WriteIo stopped Fiber",
        "chaos end sqlite-batch-invoice-status hit=true",
        "E start 2",
        "random reconciled workload=12",
    ] {
        (_, remaining) = remaining
            .split_once(marker)
            .unwrap_or_else(|| panic!("missing or out-of-order SQLite milestone {marker}"));
    }
    assert_eq!(trace, run_legacy_random("1", 12, 3, "payments"));
}

#[test]
fn random_chaos_replays_parallel_funding_under_ckb_delay() {
    let trace = run_legacy_random("8", 12, 3, "continuous");
    for marker in [
        "parallel funding G-A starts attempts=3 fault=slow-ckb",
        "parallel funding overlap=3",
        "CKB Actor Sign Slow",
        "parallel funding reconciled attempts=3 online=3 aborted=0 probes=3",
        "random reconciled workload=12",
    ] {
        assert!(
            trace.contains(marker),
            "missing parallel funding milestone {marker}"
        );
    }
    assert_eq!(trace, run_legacy_random("8", 12, 3, "continuous"));
}

#[test]
fn watchtower_restarts_and_settles_a_committed_payment_on_chain() {
    let seed = "42";
    let trace = run_fixture("watchtower-settlement", seed);
    for marker in [
        "in-flight TLC committed",
        "B watchtower mailbox stalled",
        "B CKB Watchtower get_transactions Offline",
        "B watchtower stopped",
        "B CKB Watchtower send_transaction Timeout",
        "watchtower settled in-flight TLC",
    ] {
        assert!(
            trace.contains(marker),
            "missing watchtower milestone {marker}"
        );
    }
    assert_eq!(trace, run_fixture("watchtower-settlement", seed));
}

#[test]
fn external_watchtower_recovers_its_link_and_settles_while_fiber_is_offline() {
    let seed = "43";
    let trace = run_fixture("watchtower-settlement", seed);
    let mut remaining = trace.as_str();
    for marker in [
        "watchtower mode External",
        "partition B<->W-B external watchtower RPC",
        "B external watchtower RPC create_preimage failed during partition",
        "repair B<->W-B external watchtower RPC",
        "W-B external watchtower RPC & SQLite recovery verified with preimage",
        "W-B watchtower mailbox stalled",
        "W-B CKB Watchtower get_transactions Offline",
        "W-B watchtower stopped",
        "W-B CKB Watchtower send_transaction Timeout",
        "crash B",
        "W-B external watchtower settled while B offline",
        "restart B",
        "watchtower settled in-flight TLC",
    ] {
        (_, remaining) = remaining
            .split_once(marker)
            .unwrap_or_else(|| panic!("missing or out-of-order milestone {marker}"));
    }
    assert_eq!(trace, run_fixture("watchtower-settlement", seed));
}

#[test]
fn watchtower_settles_superseded_round_variant_in_builtin_and_external_modes() {
    for (seed, mode_marker) in [
        ("42", "watchtower mode BuiltIn"),
        ("43", "watchtower mode External"),
    ] {
        let trace = run_fixture("watchtower-superseded", seed);
        for marker in [
            mode_marker,
            "A dropped peer frame from B RevokeAndAckV2",
            "watchtower recorded superseded settlement count=",
            "advance virtual Unix clock",
            "watchtowers completed settlement",
            "watchtower settled superseded-round commitment=",
        ] {
            assert!(
                trace.contains(marker),
                "seed {seed} missing milestone {marker}"
            );
        }
        assert_eq!(trace, run_fixture("watchtower-superseded", seed));
    }
}

#[test]
fn lsp_offline_delivery_buffers_recovers_and_expires_after_long_offline() {
    let seed = "42";
    let trace = run_fixture("lsp-offline-delivery", seed);
    for marker in [
        "SDK-0 RPC duplicate #1 lsp_register_tenant -> err=",
        "LSP evicted cold tenant",
        "LSP buffered payment",
        "LSP preserved Deferred delivery",
        "LSP rejected replayed registration after restart",
        "SDK-0 RPC duplicate #1 settle_invoice",
        "LSP offline buffered payment",
        "LSP long-offline buffered payment",
    ] {
        assert!(
            trace.contains(marker),
            "missing LSP offline marker {marker}"
        );
    }
    assert_eq!(trace, run_fixture("lsp-offline-delivery", seed));
}

#[test]
fn lsp_external_signer_handles_crashes_duplicates_and_watchtower_settlement() {
    let seed = "42";
    let trace = run_fixture("lsp-signer-faults", seed);
    for marker in [
        "SDK-0 abrupt crash while channel",
        "SDK-0 RPC dropped response after commit submit_channel_signature",
        "SDK-0 RPC duplicate #1 submit_channel_signature",
        "LSP channel signature replay=AlreadyApplied",
        "LSP force-closed private channel",
        "SDK-0 RPC duplicate #1 submit_watchtower_signature",
        "SDK-0 self-funded external watchtower settled commitment=",
    ] {
        assert!(
            trace.contains(marker),
            "missing LSP signer fault marker {marker}"
        );
    }
    assert_eq!(trace, run_fixture("lsp-signer-faults", seed));
}

#[test]
fn random_chaos_reconciles_public_mesh_with_lsp_and_sdk_wallets() {
    let options = ["--payments", "16", "--phases", "3", "--chaos"];
    let trace = run_random("4", &options);
    for marker in [
        "LSP service started",
        "SDK-0 start 1 tenant=",
        "SDK-1 start 1 tenant=",
        "SDK-2 start 1 tenant=",
        "bootstrapped",
        "3 SDK wallets",
        "continuous workload drained",
        "lsp-random concurrent wave settled",
        "lsp-random eviction-churn SDK-2 buffered payment settled",
        "lsp-random cooperative-close SendClosingSigned closed secondary channel",
        "lsp-random reconciled payments=8",
        "lsp-random self-funded watchtower settled",
        "UDT multihop reconciled",
        "random coverage ",
        "public_chaos_during_lsp=1",
        "udt_channels=2",
        "random reconciled workload=16",
        "lsp_payments=8",
        "lsp_self_funded_watchtower=true",
    ] {
        assert!(
            trace.contains(marker),
            "missing integrated random+LSP chaos marker {marker}"
        );
    }
    assert_eq!(trace, run_random("4", &options));
}

#[test]
fn random_chaos_recovers_immediate_received_invoice_and_sdk_removal_retry() {
    let options = ["--payments", "24", "--phases", "4", "--chaos"];
    // Seed 236: payee crashes after SettleTlcSet marks a single-path non-hold invoice `Received`
    // and before ChannelActor persists `RemoveTlc(Fulfill)`.
    let trace_236 = run_random("236", &options);
    assert!(trace_236.contains("random reconciled workload=24"));
    assert_eq!(trace_236, run_random("236", &options));

    // Seed 3027: a hosted SDK removal is initially rejected without local authorization, then
    // the next persisted signer state applies it instead of deadlocking the hosted channel.
    let trace_refund = run_random("3027", &options);
    let channel = "Hash256(0x4f970777837d2b13aca4aced26b83e546c9866104fc4789d254f8857c350edfd)";
    let rejection = format!(
        "SDK-1 poll_channel error: SDK handle_channel_status({channel}): invalid signing content: commitment validation: TLC removed without a locally authorized resolution"
    );
    let (_, recovered) = trace_refund
        .split_once(&rejection)
        .expect("hosted signer rejects the unassociated TLC removal");
    assert!(
        recovered.contains(&format!(
            "SDK-1 submit_channel_signature channel={channel} -> Applied"
        )),
        "hosted signer did not recover after the removal rejection"
    );
    assert!(trace_refund.contains("random reconciled workload=24"));
    assert_eq!(trace_refund, run_random("3027", &options));
}

#[test]
fn single_path_double_pay_prevents_double_settlement_across_processes() {
    let seed = "42";
    let trace = run_fixture("single-path-double-pay", seed);
    for marker in [
        "single-path double-pay race armed",
        "single-path double-pay verified",
    ] {
        assert!(
            trace.contains(marker),
            "missing single-path double-pay marker {marker}"
        );
    }
    assert_eq!(trace, run_fixture("single-path-double-pay", seed));
}

#[test]
fn lsp_signer_adversarial_enforces_zero_mutation_and_mixed_batches() {
    let seed = "42";
    let trace = run_fixture("lsp-signer-adversarial", seed);
    for marker in [
        "dismissed NeedConfirmation with zero store mutation",
        "SDK rejected tampered TamperNextCommitmentBalance with zero store mutation",
        "lsp_signer_adversarial passed:",
        "sdk_confirm_dismissed=1",
        "sdk_tamper_rejected=1",
        "sdk_mixed_batch_settled=1",
    ] {
        assert!(
            trace.contains(marker),
            "missing LSP adversarial marker {marker}"
        );
    }
    assert_eq!(trace, run_fixture("lsp-signer-adversarial", seed));
}

#[test]
fn force_close_adversarial_preserves_peer_fail_and_confirmed_fulfill() {
    let seed = "42";
    let trace = run_fixture("force-close-adversarial", seed);
    for marker in [
        "Probe A passed: preserved peer RemoveTlcFail across force close (attempts=1)",
        "Probe B passed: relay 2 delivered preimage upstream across RemoveConfirmedBeforeRelay crash+force-close",
    ] {
        assert!(
            trace.contains(marker),
            "missing force-close adversarial marker {marker}"
        );
    }
    assert_eq!(trace, run_fixture("force-close-adversarial", seed));
}

#[test]
fn udt_multihop_reconciles_relay_crash_and_hold_cancel_across_processes() {
    let seed = "42";
    let trace = run_fixture("udt-multihop", seed);
    for marker in [
        "opened UDT V2 channel A-B",
        "opened UDT V2 channel B-C",
        "UDT multihop reconciled A-B-C channels=2 succeeded=2 cancelled=1",
    ] {
        assert!(
            trace.contains(marker),
            "missing UDT multihop marker {marker}"
        );
    }
    assert_eq!(trace, run_fixture("udt-multihop", seed));
}

#[test]
fn liveness_hang_and_auto_force_close_replays_across_processes() {
    let seed = "42";
    let trace = run_fixture("liveness-hang-auto-force-close", seed);
    assert!(
        trace.contains("liveness_hang_and_auto_force_close passed"),
        "missing liveness summary marker"
    );
    assert_eq!(trace, run_fixture("liveness-hang-auto-force-close", seed));
}

#[test]
fn sdk_permanent_refusal_and_escape_replays_across_processes() {
    let seed = "42";
    let trace = run_fixture("sdk-permanent-refusal-escape", seed);
    assert!(
        trace.contains("sdk_permanent_refusal_and_escape passed"),
        "missing sdk refusal summary marker"
    );
    assert_eq!(trace, run_fixture("sdk-permanent-refusal-escape", seed));
}

#[test]
fn shutdown_escalation_and_race_replays_across_processes() {
    let seed = "42";
    let trace = run_fixture("shutdown-escalation-race", seed);
    assert!(
        trace.contains("shutdown_escalation_and_race passed"),
        "missing shutdown escalation summary marker"
    );
    assert_eq!(trace, run_fixture("shutdown-escalation-race", seed));
}

#[test]
fn peer_protocol_dos_and_flood_replays_across_processes() {
    let seed = "42";
    let trace = run_fixture("peer-protocol-dos-flood", seed);
    assert!(
        trace.contains("peer_protocol_dos_and_flood passed"),
        "missing peer DoS summary marker"
    );
    assert_eq!(trace, run_fixture("peer-protocol-dos-flood", seed));
}

#[test]
fn lsp_rpc_and_buffer_dos_replays_across_processes() {
    let seed = "42";
    let trace = run_fixture("lsp-rpc-buffer-dos", seed);
    assert!(
        trace.contains("lsp_rpc_and_buffer_dos passed"),
        "missing LSP DoS summary marker"
    );
    assert_eq!(trace, run_fixture("lsp-rpc-buffer-dos", seed));
}

#[test]
fn byzantine_stale_and_tamper_replays_across_processes() {
    let seed = "42";
    let trace = run_fixture("byzantine-stale-tamper", seed);
    assert!(
        trace.contains("byzantine_stale_and_tamper passed"),
        "missing Byzantine stale/tamper summary marker"
    );
    assert_eq!(trace, run_fixture("byzantine-stale-tamper", seed));
}

#[test]
fn adversarial_exhaustion_and_races_replays_across_processes() {
    let seed = "42";
    let trace = run_fixture("adversarial-exhaustion-races", seed);
    assert!(
        trace.contains("adversarial_exhaustion_and_races passed"),
        "missing exhaustion/races summary marker"
    );
    assert_eq!(trace, run_fixture("adversarial-exhaustion-races", seed));
}

#[test]
fn lsp_adversarial_exhaustion_replays_across_processes() {
    let seed = "42";
    let trace = run_fixture("lsp-adversarial-exhaustion", seed);
    assert!(
        trace.contains("lsp_adversarial_exhaustion passed"),
        "missing LSP exhaustion summary marker"
    );
    assert_eq!(trace, run_fixture("lsp-adversarial-exhaustion", seed));
}

#[test]
fn protocol_state_machine_fuzz_replays_across_processes() {
    let seed = "42";
    let trace = run_fixture("protocol-state-machine-fuzz", seed);
    assert!(
        trace.contains("protocol_state_machine_fuzz passed"),
        "missing protocol fuzz summary marker"
    );
    assert_eq!(trace, run_fixture("protocol-state-machine-fuzz", seed));
}

#[test]
fn hardening_split_write_hold_crash_recovers_invoice_settlement() {
    let trace = run_fixture("hardening-split-write-hold-crash", "42");
    assert!(trace.contains("Probe SplitWriteHoldCrash passed"));
    assert_eq!(trace, run_fixture("hardening-split-write-hold-crash", "42"));
}

#[test]
fn hardening_offer_collision_preserves_active_watchtower_channel() {
    let trace = run_fixture("hardening-offer-collision-watchtower", "42");
    assert!(trace.contains("Probe OfferCollisionWatchtower passed"));
    assert_eq!(
        trace,
        run_fixture("hardening-offer-collision-watchtower", "42")
    );
}

#[test]
fn hardening_manual_accept_respects_default_funding_ttl() {
    let trace = run_fixture("hardening-manual-accept-default-ttl", "42");
    assert!(trace.contains("Probe ManualAcceptDefaultTtl passed"));
    assert_eq!(
        trace,
        run_fixture("hardening-manual-accept-default-ttl", "42")
    );
}

#[test]
fn hardening_offline_syncing_disconnect_avoids_false_force_close() {
    let trace = run_fixture("hardening-offline-syncing-no-false-close", "42");
    assert!(trace.contains("Probe OfflineSyncingDisconnectNoFalseForceClose passed"));
    assert_eq!(
        trace,
        run_fixture("hardening-offline-syncing-no-false-close", "42")
    );
}

#[test]
fn hardening_same_number_resign_preserves_peer_response_deadline() {
    let trace = run_fixture("hardening-same-number-resign-deadline", "42");
    assert!(trace.contains("Probe SameNumberResignPreservesDeadline passed"));
    assert_eq!(
        trace,
        run_fixture("hardening-same-number-resign-deadline", "42")
    );
}

#[test]
fn hardening_finalized_force_close_allows_hosted_tenant_eviction() {
    let trace = run_fixture("hardening-finalized-hosted-tenant-idle", "42");
    assert!(trace.contains("Probe FinalizedForceCloseHostedTenantIdle passed"));
    assert_eq!(
        trace,
        run_fixture("hardening-finalized-hosted-tenant-idle", "42")
    );
}

#[test]
fn lsp_cross_tenant_delivery_isolation_replays_across_processes() {
    let trace = run_fixture("lsp-cross-tenant-delivery-isolation", "42");
    assert!(
        trace.contains("lsp_cross_tenant_delivery_isolation passed"),
        "missing pass marker in trace"
    );
    assert_eq!(
        trace,
        run_fixture("lsp-cross-tenant-delivery-isolation", "42")
    );
}

#[test]
fn lsp_active_tenant_lru_eviction_replays_across_processes() {
    let trace = run_fixture("lsp-active-tenant-lru-eviction", "42");
    assert!(
        trace.contains("lsp_active_tenant_lru_eviction passed"),
        "missing pass marker in trace"
    );
    assert_eq!(trace, run_fixture("lsp-active-tenant-lru-eviction", "42"));
}

#[test]
fn rpc_watchtower_notify_spoofing_replays_across_processes() {
    let trace = run_fixture("rpc-watchtower-notify-spoofing", "42");
    assert!(
        trace.contains("rpc_watchtower_notify_spoofing passed"),
        "missing pass marker in trace"
    );
    assert_eq!(trace, run_fixture("rpc-watchtower-notify-spoofing", "42"));
}

#[test]
fn subsystem_suite_replays_store_gossip_cch_and_ckb_reorg_across_processes() {
    let trace = run_fixture("subsystem-suite", "42");
    for marker in [
        "subsystem A live StoreActor/restore/mig_20261121/PubSubServerActor/zero-cache verified",
        "subsystem B live GossipService active/passive sync, ban, prune, policy/cursors verified",
        "subsystem C live CchActor ReceiveBTC UDT swap, crash recovery, and state-machine guards verified",
        "subsystem D live CkbTxTracingActor reorg/-1111/WatchedInputSpent/exclusion/pagination verified",
        "subsystem_suite passed",
    ] {
        assert!(
            trace.contains(marker),
            "missing subsystem-suite marker {marker}"
        );
    }
    assert_eq!(trace, run_fixture("subsystem-suite", "42"));
}

#[test]
fn regression_corpus_cli_runs_fast_fixtures_with_coverage_gate() {
    let corpus_dir = tempfile::tempdir().expect("temp corpus dir");
    let corpus_file = corpus_dir.path().join("fast.txt");
    std::fs::write(
        &corpus_file,
        concat!(
            "fixture faults 42 # disk/tcp/power-loss fault coverage\n",
            "fixture multihop 42 # dual-write pause coverage\n",
            "fixture lsp-offline-delivery 42 # LSP dual-write pause coverage\n",
            "fixture subsystem-suite 42 # fast subsystem check\n",
        ),
    )
    .expect("write temp corpus");
    let output = Command::new(env!("CARGO_BIN_EXE_fiber-dst"))
        .args([
            "corpus",
            corpus_file.to_str().expect("utf8 path"),
            "--fixtures-only",
            "--assert-coverage",
        ])
        .env_remove("RUST_LOG")
        .output()
        .expect("run fiber-dst corpus");
    check_output(&output, "corpus", "fast");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for marker in [
        "PASS fixture faults 42",
        "PASS fixture multihop 42",
        "PASS fixture lsp-offline-delivery 42",
        "PASS fixture subsystem-suite 42",
    ] {
        assert!(
            stdout.contains(marker),
            "missing corpus marker {marker} in stdout: {stdout}"
        );
    }
}

fn assert_coverage_fixture_replays(name: &str, terminal: &str) {
    let directory = tempfile::tempdir().expect("coverage fixture reports");
    let run = |iteration| {
        let path = directory.path().join(format!("{iteration}.json"));
        let output = Command::new(env!("CARGO_BIN_EXE_fiber-dst"))
            .args(["fixture", name, "42", "--assert-coverage", "--report-json"])
            .arg(&path)
            .env_remove("RUST_LOG")
            .env("FIBER_SECRET_KEY_PASSWORD", "fiber-dst-fixture")
            .output()
            .expect("start coverage fixture");
        check_output(&output, name, "42");
        let trace = String::from_utf8(output.stdout).expect("fixture trace");
        assert!(
            trace.contains(terminal),
            "{name} did not reach its final checks"
        );
        (
            trace,
            std::fs::read(path).expect("read coverage fixture report"),
        )
    };
    let baseline = run(0);
    for iteration in 1..3 {
        assert_eq!(baseline, run(iteration), "{name} replay diverged");
    }
}

#[test]
fn circular_rebalance_replays() {
    // Catches rejecting self-payments or skipping the final TLC back to the sender.
    assert_coverage_fixture_replays("circular-rebalance", "circular rebalance settled A-B-C-A");
}

#[test]
fn private_hinted_payment_replays() {
    // Catches dropping hop hints in pathfinding or accidentally advertising the private edge.
    assert_coverage_fixture_replays("private-hinted-route", "private hinted route settled");
}

#[test]
fn gossip_partition_convergence_replays() {
    // Catches ignoring the new signed fee after reconnect or updating the payer during isolation.
    assert_coverage_fixture_replays(
        "gossip-partition-reroute",
        "gossip partition kept the old B-D fee until healing",
    );
}

#[test]
fn shared_watchtower_contention_replays() {
    // Catches dropping a client's watch data or reusing a fee input across the two sweeps.
    assert_coverage_fixture_replays(
        "shared-watchtower-contention",
        "shared external watchtower settled both",
    );
}

#[test]
fn watchtower_reorg_restart_replays() {
    // Catches losing the watch snapshot on restart or treating a timed-out submission as a spend.
    assert_coverage_fixture_replays(
        "watchtower-reorg-restart",
        "onchain_watchtower_reorg_resweep passed",
    );
}

#[test]
fn funding_hash_migration_and_abort_replay() {
    // Catches leaving holds under the old hash, losing them on migration, or ignoring abort.
    assert_coverage_fixture_replays("real-funding-reservations", "all 4 wallet inputs reusable");
}
