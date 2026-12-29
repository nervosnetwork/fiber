use super::{hash_map_with_capacity, hash_set_with_capacity, new_hash_map, new_hash_set};

#[test]
fn test_collections_helpers_basic() {
    let mut map = hash_map_with_capacity::<u32, &str>(4);
    map.insert(1, "a");
    map.insert(2, "b");
    assert_eq!(map.get(&1), Some(&"a"));
    assert_eq!(map.len(), 2);

    let mut set = hash_set_with_capacity::<u32>(4);
    set.insert(10);
    set.insert(20);
    assert!(set.contains(&10));
    assert_eq!(set.len(), 2);

    let empty_map = new_hash_map::<u32, u32>();
    assert!(empty_map.is_empty());
    let empty_set = new_hash_set::<u32>();
    assert!(empty_set.is_empty());
}

#[cfg(feature = "simulation")]
#[test]
fn test_deterministic_hash_map_order_is_stable() {
    let build = || {
        let mut map = new_hash_map::<u64, u64>();
        for i in 0..32u64 {
            map.insert(i, i * 10);
        }
        map.into_iter().collect::<Vec<_>>()
    };

    let first = build();
    let second = build();
    assert_eq!(first, second);
}
