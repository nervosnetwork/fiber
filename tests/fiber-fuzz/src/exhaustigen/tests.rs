use std::collections::BTreeSet;

use super::ExhaustiGen;

#[test]
fn enumerates_exact_factorials_for_1_through_5() {
    let mut expected = 1usize;
    for n in 1..=5usize {
        expected *= n;
        let mut g = ExhaustiGen::new();
        let mut seen = BTreeSet::new();
        let mut count = 0usize;
        while !g.done() {
            let mut arr: Vec<u8> = (0..n as u8).collect();
            g.shuffle(&mut arr);
            seen.insert(arr);
            count += 1;
        }
        assert_eq!(count, expected, "n={n} permutation count");
        assert_eq!(seen.len(), expected, "n={n} distinct permutations");
    }
}

#[test]
fn enumerates_data_dependent_branch_trees() {
    let mut g = ExhaustiGen::new();
    let mut combos = Vec::new();
    while !g.done() {
        let branch = g.bool();
        let val = if branch {
            g.range_inclusive(10, 12)
        } else {
            g.int_inclusive(1)
        };
        combos.push((branch, val));
    }
    assert_eq!(
        combos,
        vec![(false, 0), (false, 1), (true, 10), (true, 11), (true, 12),]
    );
}
