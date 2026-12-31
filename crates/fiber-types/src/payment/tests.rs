use super::*;

impl PaymentSession {
    pub fn all_attempts_with_status(&self) -> Vec<(u64, AttemptStatus, Option<String>, u32, u128)> {
        self.cached_attempts
            .iter()
            .map(|a| {
                (
                    a.id,
                    a.status,
                    a.last_error.clone(),
                    a.tried_times,
                    a.route.receiver_amount(),
                )
            })
            .collect()
    }
}

#[test]
fn test_tlc_number_limit_error_wire_roundtrip() {
    let error = TlcErr::new(TlcErrorCode::TlcNumberExceedLimit);
    let bytes = error.serialize();
    assert_eq!(TlcErr::deserialize(&bytes), Some(error));
    assert_eq!(u16::from(TlcErrorCode::TlcNumberExceedLimit), UPDATE | 27);
}

#[test]
fn test_tlc_error_code_append_preserves_persisted_variant_indices() {
    // `PaymentSession::last_error_code` uses serde/bincode's variant index,
    // not the explicit u16 protocol code. Older indices must not move.
    assert_eq!(
        bincode::serialize(&TlcErrorCode::TemporaryChannelFailure).unwrap(),
        6_u32.to_le_bytes()
    );
    assert_eq!(
        bincode::serialize(&TlcErrorCode::IncorrectTlcDirection).unwrap(),
        24_u32.to_le_bytes()
    );
    assert_eq!(
        bincode::serialize(&TlcErrorCode::TlcNumberExceedLimit).unwrap(),
        25_u32.to_le_bytes()
    );
}
