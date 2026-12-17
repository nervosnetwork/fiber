use super::*;

impl<S> NetworkGraph<S>
where
    S: NetworkGraphStateStore
        + ChannelActorStateStore
        + GossipMessageStore
        + Clone
        + Send
        + Sync
        + 'static,
{
    pub(crate) fn set_fixed_rand_expiry_delta(&mut self, expiry_delta: u64) {
        self.fixed_rand_expiry_delta = Some(expiry_delta);
    }
}

#[test]
fn default_rate_fits_when_the_tenfold_estimate_does_not() {
    let generous = vec![1_010, 1_000];
    let minimal = vec![101, 1_000];
    let (chosen, routing) =
        choose_jit_trampoline_fees(generous.clone(), minimal.clone(), 1_010, 1_000, 2_010).unwrap();
    assert_eq!(chosen, generous);
    assert_eq!(routing, 1_010);

    let (chosen, routing) =
        choose_jit_trampoline_fees(generous.clone(), minimal.clone(), 101, 1_000, 1_101).unwrap();
    assert_eq!(chosen, minimal);
    assert_eq!(routing, 101);

    assert!(choose_jit_trampoline_fees(generous, minimal, 100, 1_000, 1_100).is_err());
}
