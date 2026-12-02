use ckb_types::packed::OutPoint;

use crate::channel::{
    ChannelTlcInfo, ChannelUpdateChannelFlags, ChannelUpdateInfo, ChannelUpdateMessageFlags,
};
use crate::primitives::Hash256;
use crate::protocol::ChannelUpdate;

fn sample_channel_update(timestamp: u64, fee_rate: u128) -> ChannelUpdate {
    ChannelUpdate {
        signature: None,
        chain_hash: Hash256::default(),
        channel_outpoint: OutPoint::default(),
        timestamp,
        message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
        channel_flags: ChannelUpdateChannelFlags::empty(),
        tlc_expiry_delta: 40,
        tlc_minimum_value: 1_000,
        tlc_fee_proportional_millionths: fee_rate,
    }
}

#[test]
fn test_tm03_channel_update_info_from_channel_update_saturates_fee_rate() {
    let overflow_update = sample_channel_update(1_000, 1u128 << 64);
    let info = ChannelUpdateInfo::from(&overflow_update);
    assert_eq!(
        info.fee_rate,
        u64::MAX,
        "TM-03: 2^64 fee rate must saturate to u64::MAX, never truncate to 0"
    );

    let max_u64_update = sample_channel_update(1_001, u64::MAX as u128);
    assert_eq!(ChannelUpdateInfo::from(&max_u64_update).fee_rate, u64::MAX);

    let normal_update = sample_channel_update(1_002, 1_234);
    assert_eq!(ChannelUpdateInfo::from(&normal_update).fee_rate, 1_234);
}

#[test]
fn test_tm03_channel_update_info_from_channel_tlc_info_saturates_fee_rate() {
    let overflow_tlc_info = ChannelTlcInfo {
        enabled: true,
        timestamp: 2_000,
        tlc_expiry_delta: 40,
        tlc_minimum_value: 1_000,
        tlc_fee_proportional_millionths: (1u128 << 64) + 7,
    };
    let info = ChannelUpdateInfo::from(&overflow_tlc_info);
    assert_eq!(
        info.fee_rate,
        u64::MAX,
        "TM-03: > u64::MAX fee rate in ChannelTlcInfo must saturate to u64::MAX, never truncate"
    );
}
