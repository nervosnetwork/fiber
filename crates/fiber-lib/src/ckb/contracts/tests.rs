use std::collections::HashMap;

use ckb_types::{
    core::{DepType, ScriptHashType},
    packed::{Byte32, CellDep, OutPoint, Script},
    prelude::*,
    H256,
};
use fiber_types::{UdtArgInfo, UdtCellDep, UdtCfgInfos, UdtDep, UdtScript};

use super::{Contract, ContractsContext, ContractsContextError, ContractsInfo, ScriptCellDep};

fn sample_cell_dep(tx_hash_byte: u8, index: u32) -> CellDep {
    CellDep::new_builder()
        .out_point(OutPoint::new(
            Byte32::from_slice(&[tx_hash_byte; 32]).unwrap(),
            index,
        ))
        .dep_type(DepType::Code)
        .build()
}

fn sample_udt_script(code_hash_byte: u8) -> Script {
    Script::new_builder()
        .code_hash(Byte32::from_slice(&[code_hash_byte; 32]).unwrap())
        .hash_type(ScriptHashType::Data2)
        .args([1u8, 2u8])
        .build()
}

fn context_with_udt_whitelist(
    funding_dep: CellDep,
    udt_whitelist: UdtCfgInfos,
) -> ContractsContext {
    let mut script_cell_deps = HashMap::new();
    script_cell_deps.insert(
        Contract::FundingLock,
        vec![ScriptCellDep::CellDep(funding_dep)],
    );
    ContractsContext {
        contracts: ContractsInfo {
            contract_default_scripts: HashMap::new(),
            script_cell_deps,
            udt_whitelist,
        },
        type_id_resolver: None,
    }
}

#[cfg_attr(not(target_arch = "wasm32"), tokio::test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
async fn test_get_cell_deps_propagates_unknown_udt_error() {
    let funding_dep = sample_cell_dep(1, 0);
    let ctx = context_with_udt_whitelist(funding_dep.clone(), UdtCfgInfos(vec![]));

    let base_deps = ctx
        .get_cell_deps_with_udt(vec![Contract::FundingLock], &None)
        .await
        .expect("CKB cell deps should succeed");
    assert_eq!(base_deps.len(), 1);
    assert_eq!(base_deps.get(0).unwrap(), funding_dep);

    let unknown_udt = sample_udt_script(9);
    let err = ctx
        .get_cell_deps_with_udt(vec![Contract::FundingLock], &Some(unknown_udt.clone()))
        .await
        .expect_err("unknown UDT script must return CannotResolveUdtInfo");
    match err {
        ContractsContextError::CannotResolveUdtInfo(script) => {
            assert_eq!(script, unknown_udt);
        }
        other => panic!("expected CannotResolveUdtInfo, got {:?}", other),
    }
}

#[cfg_attr(not(target_arch = "wasm32"), tokio::test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
async fn test_get_cell_deps_propagates_unresolvable_udt_type_id_error() {
    let funding_dep = sample_cell_dep(1, 0);
    let udt_script = sample_udt_script(7);
    let type_id_script = Script::new_builder()
        .code_hash(Byte32::from_slice(&[5u8; 32]).unwrap())
        .hash_type(ScriptHashType::Type)
        .args([42u8; 32])
        .build();
    let udt_info = UdtArgInfo {
        name: "TestUDT".to_string(),
        script: UdtScript {
            code_hash: H256::from([7u8; 32]),
            hash_type: ScriptHashType::Data2,
            args: "0x".to_string(),
        },
        auto_accept_amount: None,
        cell_deps: vec![UdtDep {
            cell_dep: None,
            type_id: Some(type_id_script.clone().into()),
        }],
    };
    let ctx = context_with_udt_whitelist(funding_dep, UdtCfgInfos(vec![udt_info]));

    let err = ctx
        .get_cell_deps_with_udt(vec![Contract::FundingLock], &Some(udt_script))
        .await
        .expect_err("unresolvable UDT TypeID cell dep must propagate error");
    match err {
        ContractsContextError::CannotResolveCellDep(script) => {
            assert_eq!(script, type_id_script);
        }
        other => panic!("expected CannotResolveCellDep, got {:?}", other),
    }
}

#[cfg_attr(not(target_arch = "wasm32"), tokio::test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
async fn test_get_cell_deps_includes_udt_deps_when_resolvable() {
    let funding_dep = sample_cell_dep(1, 0);
    let udt_dep = sample_cell_dep(2, 1);
    let udt_script = sample_udt_script(8);
    let udt_info = UdtArgInfo {
        name: "TestUDT".to_string(),
        script: UdtScript {
            code_hash: H256::from([8u8; 32]),
            hash_type: ScriptHashType::Data2,
            args: "0x".to_string(),
        },
        auto_accept_amount: None,
        cell_deps: vec![UdtDep {
            cell_dep: Some(UdtCellDep {
                out_point: udt_dep.out_point().into(),
                dep_type: DepType::Code,
            }),
            type_id: None,
        }],
    };
    let ctx = context_with_udt_whitelist(funding_dep.clone(), UdtCfgInfos(vec![udt_info]));

    let deps = ctx
        .get_cell_deps_with_udt(vec![Contract::FundingLock], &Some(udt_script))
        .await
        .expect("resolvable UDT cell deps should succeed");
    assert_eq!(deps.len(), 2);
    assert_eq!(deps.get(0).unwrap(), funding_dep);
    assert_eq!(deps.get(1).unwrap(), udt_dep);
}
