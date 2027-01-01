use super::*;

struct LockDepResolver {
    lock: Script,
    dep: Option<packed::CellDep>,
}

impl CellDepResolver for LockDepResolver {
    fn resolve(&self, script: &Script) -> Option<packed::CellDep> {
        (script == &self.lock).then(|| self.dep.clone()).flatten()
    }
}

fn builder(peer_tx: Option<TransactionView>) -> FundingTxBuilder {
    let script = Script::default();
    FundingTxBuilder {
        funding_tx: FundingTx { tx: peer_tx },
        request: FundingRequest::default(),
        context: FundingContext {
            rpc_url: String::new(),
            funding_source_lock_script: script.clone(),
            funding_source_lock_script_cell_deps: vec![],
            funding_cell_lock_script: script,
            funding_udt_type_script: None,
        },
    }
}

fn context_with_unreachable_rpc() -> FundingContext {
    let mut context = builder(None).context;
    // Keep the URL parseable if duplicate validation regresses and reaches RPC setup.
    context.rpc_url = "http://127.0.0.1:9".to_string();
    context
}

fn output(capacity: u64) -> packed::CellOutput {
    packed::CellOutput::new_builder()
        .capacity(Capacity::shannons(capacity).pack())
        .build()
}

fn input(seed: u8) -> CellInput {
    CellInput::new(
        packed::OutPoint::new(packed::Byte32::from_slice(&[seed; 32]).unwrap(), 0),
        0,
    )
}

#[tokio::test]
async fn test_peer_funding_rejects_duplicate_inputs_before_chain_lookup() {
    let remote_tx = packed::Transaction::default()
        .as_advanced_builder()
        .set_inputs(vec![input(1), input(1)])
        .set_outputs(vec![output(0)])
        .set_outputs_data(vec![packed::Bytes::default()])
        .build();
    let mut funding_tx = FundingTx::default();
    let result = funding_tx
        .update_for_peer(remote_tx, context_with_unreachable_rpc(), 0)
        .await;

    assert!(matches!(result, Err(FundingError::InvalidPeerFundingTx)));
    assert!(funding_tx.tx.is_none());
}

#[tokio::test]
async fn test_peer_funding_rejects_reuse_of_local_input() {
    let local_tx = packed::Transaction::default()
        .as_advanced_builder()
        .set_inputs(vec![input(1)])
        .set_outputs(vec![output(0)])
        .set_outputs_data(vec![packed::Bytes::default()])
        .build();
    let remote_tx = local_tx
        .as_advanced_builder()
        .set_inputs(vec![input(1), input(1)])
        .build();
    let mut funding_tx = FundingTx {
        tx: Some(local_tx.clone()),
    };

    let result = funding_tx
        .update_for_peer(remote_tx, context_with_unreachable_rpc(), 0)
        .await;

    assert!(matches!(result, Err(FundingError::InvalidPeerFundingTx)));
    assert_eq!(funding_tx.tx, Some(local_tx));
}

#[tokio::test]
async fn test_peer_funding_rejects_duplicate_cell_deps() {
    let dep = packed::CellDep::new_builder()
        .out_point(input(1).previous_output())
        .build();
    let remote_tx = packed::Transaction::default()
        .as_advanced_builder()
        .set_cell_deps(vec![dep.clone(), dep])
        .set_outputs(vec![output(0)])
        .set_outputs_data(vec![packed::Bytes::default()])
        .build();
    let mut funding_tx = FundingTx::default();

    let result = funding_tx
        .update_for_peer(remote_tx, context_with_unreachable_rpc(), 0)
        .await;

    assert!(matches!(result, Err(FundingError::InvalidPeerFundingTx)));
    assert!(funding_tx.tx.is_none());
}

#[tokio::test]
async fn test_peer_funding_rejects_duplicate_header_deps() {
    let header = packed::Byte32::from_slice(&[1; 32]).expect("header hash");
    let remote_tx = packed::Transaction::default()
        .as_advanced_builder()
        .set_header_deps(vec![header.clone(), header])
        .set_outputs(vec![output(0)])
        .set_outputs_data(vec![packed::Bytes::default()])
        .build();
    let mut funding_tx = FundingTx::default();

    let result = funding_tx
        .update_for_peer(remote_tx, context_with_unreachable_rpc(), 0)
        .await;

    assert!(matches!(result, Err(FundingError::InvalidPeerFundingTx)));
    assert!(funding_tx.tx.is_none());
}

#[test]
fn test_funding_peer_output_order_with_local_udt_change() {
    let peer_tx = packed::Transaction::default()
        .as_advanced_builder()
        .set_outputs(vec![output(100), output(200), output(300)])
        .set_outputs_data(vec![[1].pack(), [2].pack(), [3].pack()])
        .build();
    let tx = builder(Some(peer_tx)).assemble_base_tx(
        output(400),
        [4].pack(),
        vec![],
        vec![output(500)],
        vec![[5].pack()],
        HashSet::new(),
    );

    assert_eq!(
        tx.outputs().into_iter().collect::<Vec<_>>(),
        vec![output(400), output(200), output(300), output(500)]
    );
    assert_eq!(
        tx.outputs_data().into_iter().collect::<Vec<_>>(),
        vec![[4].pack(), [2].pack(), [3].pack(), [5].pack()]
    );
}

#[test]
fn test_funding_local_udt_witness_after_peer_inputs() {
    let peer_tx = packed::Transaction::default()
        .as_advanced_builder()
        .set_inputs(vec![input(1), input(2)])
        .build();
    let tx = builder(Some(peer_tx)).assemble_base_tx(
        output(400),
        packed::Bytes::default(),
        vec![input(3), input(4)],
        vec![],
        vec![],
        HashSet::new(),
    );
    let witnesses: Vec<_> = tx.witnesses().into_iter().collect();
    assert_eq!(witnesses.len(), 3);
    assert!(is_secp_sighash_placeholder_witness(
        witnesses[0].raw_data().as_ref()
    ));
    assert!(witnesses[1].raw_data().is_empty());
    assert!(is_secp_sighash_placeholder_witness(
        witnesses[2].raw_data().as_ref()
    ));
    let signed_witness = packed::WitnessArgs::new_builder()
        .lock(Some(molecule::bytes::Bytes::from(vec![1u8; 65])).pack())
        .build();
    assert_eq!(
        witnesses[2].raw_data().len(),
        signed_witness.as_slice().len()
    );
    let signed_tx = tx
        .as_advanced_builder()
        .set_witnesses(vec![
            witnesses[0].clone(),
            witnesses[1].clone(),
            signed_witness.as_bytes().pack(),
        ])
        .build();
    assert_eq!(
        tx.data().as_slice().len(),
        signed_tx.data().as_slice().len()
    );
}

#[test]
fn test_funding_local_udt_witness_first_input() {
    let tx = builder(None).assemble_base_tx(
        output(400),
        packed::Bytes::default(),
        vec![input(3), input(4)],
        vec![],
        vec![],
        HashSet::new(),
    );
    assert_eq!(tx.witnesses().len(), 1);
    assert!(is_secp_sighash_placeholder_witness(
        tx.witnesses().get(0).unwrap().raw_data().as_ref()
    ));
}

#[test]
fn test_funding_udt_lock_dep_without_ckb_inputs() {
    let builder = builder(None);
    let dep = packed::CellDep::new_builder().build();
    let resolver = LockDepResolver {
        lock: builder.context.funding_source_lock_script.clone(),
        dep: Some(dep.clone()),
    };
    let mut deps = HashSet::new();
    builder
        .add_udt_lock_dep(&resolver, &[input(1), input(2)], &mut deps)
        .expect("UDT lock dependency resolved");
    let tx = builder.assemble_base_tx(
        output(400),
        packed::Bytes::default(),
        vec![input(1), input(2)],
        vec![],
        vec![],
        deps,
    );
    assert_eq!(tx.cell_deps().len(), 1);
    assert_eq!(tx.cell_deps().get(0), Some(dep));
}

#[test]
fn test_funding_udt_lock_dep_is_deduplicated() {
    let builder = builder(None);
    let dep = packed::CellDep::new_builder().build();
    let resolver = LockDepResolver {
        lock: builder.context.funding_source_lock_script.clone(),
        dep: Some(dep.clone()),
    };
    let mut deps = HashSet::from([dep]);
    builder
        .add_udt_lock_dep(&resolver, &[input(1)], &mut deps)
        .expect("existing dependency is valid");
    assert_eq!(deps.len(), 1);
}

#[test]
fn test_funding_udt_lock_dep_missing_fails() {
    let builder = builder(None);
    let resolver = LockDepResolver {
        lock: builder.context.funding_source_lock_script.clone(),
        dep: None,
    };
    let mut deps = HashSet::new();
    assert!(matches!(
        builder.add_udt_lock_dep(&resolver, &[input(1)], &mut deps),
        Err(TxBuilderError::ResolveCellDepFailed(_))
    ));
    builder
        .add_udt_lock_dep(&resolver, &[], &mut deps)
        .expect("no UDT input needs no lock dep");
}

#[test]
fn test_build_funding_cell_sponsors_remote_reserve_for_ckb_and_udt() {
    let mut b = builder(None);
    b.request = FundingRequest {
        script: Script::default(),
        udt_type_script: None,
        local_amount: 100_000_000_000,
        funding_fee_rate: 1000,
        remote_amount: 0,
        local_reserved_ckb_amount: 10_000_000_000,
        remote_reserved_ckb_amount: 10_000_000_000,
        sponsor_remote_reserve: true,
    };
    let (output, data) = b.build_funding_cell().expect("ckb sponsored cell");
    let capacity: u64 = output.capacity().unpack();
    assert_eq!(capacity, 120_000_000_000);
    assert_eq!(data, packed::Bytes::default());

    b.request.sponsor_remote_reserve = false;
    let (unsponsored_output, _) = b.build_funding_cell().expect("ckb unsponsored cell");
    let unsponsored_capacity: u64 = unsponsored_output.capacity().unpack();
    assert_eq!(unsponsored_capacity, 110_000_000_000);

    let udt_script = packed::Script::new_builder()
        .code_hash(packed::Byte32::from_slice(&[9u8; 32]).unwrap())
        .build();
    b.request.udt_type_script = Some(udt_script.clone());
    b.request.local_amount = 1_000_000;
    b.request.local_reserved_ckb_amount = 14_200_000_000;
    b.request.remote_reserved_ckb_amount = 14_200_000_000;
    b.request.sponsor_remote_reserve = true;
    let (udt_output, udt_data) = b.build_funding_cell().expect("udt sponsored cell");
    let udt_capacity: u64 = udt_output.capacity().unpack();
    assert_eq!(udt_capacity, 28_400_000_000);
    assert_eq!(udt_output.type_().to_opt(), Some(udt_script.clone()));
    assert_eq!(udt_data.raw_data().as_ref(), &1_000_000u128.to_le_bytes());

    // If peer output already exists (remote_funded == true), remote reserve must not be double-counted.
    let existing_peer_tx = packed::Transaction::default()
        .as_advanced_builder()
        .set_outputs(vec![packed::CellOutput::new_builder()
            .capacity(Capacity::shannons(14_200_000_000).pack())
            .type_(Some(udt_script).pack())
            .build()])
        .set_outputs_data(vec![0u128.to_le_bytes().to_vec().pack()])
        .build();
    let b_after_remote = FundingTxBuilder {
        funding_tx: FundingTx {
            tx: Some(existing_peer_tx),
        },
        request: b.request.clone(),
        context: b.context.clone(),
    };
    let (combined_udt_output, _) = b_after_remote
        .build_funding_cell()
        .expect("udt cell after remote added");
    let combined_udt_capacity: u64 = combined_udt_output.capacity().unpack();
    assert_eq!(combined_udt_capacity, 28_400_000_000);

    // Overflow on sponsored reserve returns FundingError::OverflowError.
    b.request.remote_reserved_ckb_amount = u64::MAX;
    assert!(matches!(
        b.build_funding_cell(),
        Err(FundingError::OverflowError)
    ));
}
