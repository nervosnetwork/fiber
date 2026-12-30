use super::channel::FUNDING_CELL_WITNESS_LEN;
use crate::ckb::contracts::{
    check_udt_script, get_cell_deps_count, get_script_by_contract, Contract,
};
use crate::fiber::channel::{
    occupied_capacity, tlc_expiry_delay, ProcessingChannelError, ProcessingChannelResult,
    DEFAULT_COMMITMENT_FEE_RATE, DEFAULT_FEE_RATE, MAX_COMMITMENT_DELAY_EPOCHS,
    MAX_TLC_NUMBER_IN_FLIGHT, MIN_COMMITMENT_DELAY_EPOCHS,
};
use crate::fiber::config::{
    DEFAULT_MIN_SHUTDOWN_FEE, MAX_PAYMENT_TLC_EXPIRY_LIMIT, MIN_TLC_EXPIRY_DELTA,
};
use crate::utils::arithmetic::checked_mul_u128;
use ckb_types::core::{EpochNumberWithFraction, TransactionBuilder};
use ckb_types::packed::{Bytes, CellDep, Script};
use ckb_types::prelude::{Builder, PackVec};
use ckb_types::{
    core::FeeRate,
    packed::{CellInput, CellOutput},
    prelude::Pack,
};
use fiber_types::ChannelFeatures;
use molecule::prelude::Entity;

const FEE_RATE_WEIGHT_SCALE: u128 = 1000;

/// Maximum funding fee rate a peer may request.
///
/// The funding fee rate is supplied by the channel opener and is applied to the
/// acceptor's own capacity when the funding transaction is balanced. Without an
/// upper bound a peer could make the acceptor pay an arbitrarily large miner
/// fee. The default fee rate is 1,000 shannons/KB, so 100x still leaves plenty
/// of room for legitimate fee spikes while keeping the worst-case fee tiny.
pub(crate) const MAX_FUNDING_FEE_RATE: u64 = DEFAULT_FEE_RATE * 100;

/// Maximum commitment fee rate a peer may request.
///
/// The commitment fee rate is supplied by the channel opener and also acts as
/// the lower bound on cooperative shutdown fee rates (`check_shutdown_fee_rate`).
/// Without an upper bound a malicious opener with a large reserve can force an
/// acceptor with a default reserve into a channel it can never cooperatively
/// close. 100x the default rate leaves ample room for legitimate fee spikes
/// while keeping the worst-case commitment fee well below the default reserve.
pub(crate) const MAX_COMMITMENT_FEE_RATE: u64 = DEFAULT_COMMITMENT_FEE_RATE * 100;

fn commitment_tx_size(udt_type_script: &Option<Script>) -> usize {
    let commitment_lock_args_len = ChannelFeatures::LOCK_ARGS_LEN;
    let commitment_lock_script = get_script_by_contract(
        Contract::CommitmentLock,
        &vec![0u8; commitment_lock_args_len],
    );
    let cell_deps_count = get_cell_deps_count(vec![Contract::FundingLock], udt_type_script);
    let cell_deps = vec![CellDep::default(); cell_deps_count].pack();

    let (output, output_data) = if let Some(type_script) = udt_type_script {
        let output = CellOutput::new_builder()
            .lock(commitment_lock_script)
            .type_(Some(type_script.clone()).pack())
            .capacity(0u64)
            .build();
        let output_data = (0_u128).to_le_bytes().pack();
        (output, output_data)
    } else {
        let output = CellOutput::new_builder()
            .capacity(0u64)
            .lock(commitment_lock_script)
            .build();
        (output, Bytes::default())
    };

    let mock_commitment_tx = TransactionBuilder::default()
        .cell_deps(cell_deps)
        .input(CellInput::default())
        .output(output)
        .output_data(output_data)
        .set_witnesses(vec![[0; FUNDING_CELL_WITNESS_LEN].pack()])
        .build();
    mock_commitment_tx.data().serialized_size_in_block()
}

pub(crate) fn shutdown_tx_size(
    udt_type_script: &Option<Script>,
    shutdown_scripts: (Script, Script),
) -> usize {
    let (script_a, script_b) = shutdown_scripts;
    let cell_deps_count = get_cell_deps_count(vec![Contract::FundingLock], udt_type_script);
    let cell_deps = vec![CellDep::default(); cell_deps_count].pack();

    let (outputs, outputs_data) = if let Some(type_script) = udt_type_script {
        let output_a = CellOutput::new_builder()
            .lock(script_a)
            .type_(Some(type_script.clone()).pack())
            .capacity(0u64)
            .build();
        let output_b = CellOutput::new_builder()
            .lock(script_b)
            .type_(Some(type_script.clone()).pack())
            .capacity(0u64)
            .build();
        let dummy_output_data = (0_u128).to_le_bytes().pack();

        let outputs = [output_a, output_b];
        let outputs_data = [dummy_output_data.clone(), dummy_output_data];
        (outputs, outputs_data.to_vec())
    } else {
        let output_a = CellOutput::new_builder()
            .capacity(0u64)
            .lock(script_a)
            .build();
        let output_b = CellOutput::new_builder()
            .capacity(0u64)
            .lock(script_b)
            .build();
        let outputs = [output_a, output_b];
        (outputs, vec![Bytes::default(); 2])
    };

    let mock_shutdown_tx = TransactionBuilder::default()
        .cell_deps(cell_deps)
        .input(CellInput::default())
        .set_outputs(outputs.to_vec())
        .set_outputs_data(outputs_data.to_vec())
        .set_witnesses(vec![[0; FUNDING_CELL_WITNESS_LEN].pack()])
        .build();
    mock_shutdown_tx.data().serialized_size_in_block()
}

pub(crate) fn checked_calculate_commitment_tx_fee(
    fee_rate: u64,
    udt_type_script: &Option<Script>,
) -> Result<u64, ProcessingChannelError> {
    let fee_rate: FeeRate = FeeRate::from_u64(fee_rate);
    let tx_size = commitment_tx_size(udt_type_script) as u64;
    checked_fee_from_rate(fee_rate, tx_size, "Commitment")
}

pub(crate) fn checked_calculate_shutdown_tx_fee(
    fee_rate: u64,
    udt_type_script: &Option<Script>,
    shutdown_scripts: (Script, Script),
) -> Result<u64, ProcessingChannelError> {
    let fee_rate: FeeRate = FeeRate::from_u64(fee_rate);
    let tx_size = shutdown_tx_size(udt_type_script, shutdown_scripts) as u64;
    checked_fee_from_rate(fee_rate, tx_size, "Shutdown")
}

fn checked_fee_from_rate(
    fee_rate: FeeRate,
    tx_size: u64,
    tx_kind: &str,
) -> Result<u64, ProcessingChannelError> {
    let context = format!("{} fee calculation", tx_kind);
    let fee = checked_mul_u128(u128::from(fee_rate.as_u64()), u128::from(tx_size), &context)?
        / FEE_RATE_WEIGHT_SCALE;
    u64::try_from(fee).map_err(|_| {
        ProcessingChannelError::InvalidParameter(format!(
            "{} fee rate {} overflows {} fee calculation for transaction size {}",
            tx_kind,
            fee_rate,
            tx_kind.to_lowercase(),
            tx_size
        ))
    })
}

pub(crate) fn calculate_fee_with_base(
    amount: u128,
    fee_proportational_millionths: u128,
    base: u128,
) -> Result<u128, String> {
    if base == 0 {
        return Err("fee calculation base must not be 0".to_string());
    }
    let fee = fee_proportational_millionths
        .checked_mul(amount)
        .ok_or_else(|| {
            format!(
                "fee_proportational_millionths {} * amount {} overflow",
                fee_proportational_millionths, amount
            )
        })?;
    let base_fee = fee / base;
    let remainder = fee % base;
    if remainder > 0 {
        base_fee
            .checked_add(1)
            .ok_or_else(|| "fee calculation overflows while rounding up".to_string())
    } else {
        Ok(base_fee)
    }
}

pub(crate) fn calculate_tlc_forward_fee(
    amount: u128,
    fee_proportational_millionths: u128,
) -> Result<u128, String> {
    calculate_fee_with_base(amount, fee_proportational_millionths, 1_000_000)
}

pub(crate) fn check_commitment_reserved_fee(
    commitment_fee_rate: u64,
    udt_type_script: &Option<Script>,
    reserved_fee: u64,
) -> ProcessingChannelResult {
    let commitment_fee = checked_calculate_commitment_tx_fee(commitment_fee_rate, udt_type_script)?;
    let required_reserved_fee = commitment_fee.checked_mul(2).ok_or_else(|| {
        ProcessingChannelError::InvalidParameter(format!(
            "Commitment fee {} overflows while checking twice the reserved fee",
            commitment_fee
        ))
    })?;
    if required_reserved_fee > reserved_fee {
        return Err(ProcessingChannelError::InvalidParameter(format!(
                "Commitment fee {} which calculated by commitment fee rate {} is larger than half of reserved fee {}",
                commitment_fee, commitment_fee_rate, reserved_fee
            )));
    }

    Ok(())
}

fn minimum_acceptor_reserved_ckb_amount(
    udt_type_script: &Option<Script>,
) -> Result<u64, ProcessingChannelError> {
    let occupied_capacity = occupied_capacity(&Script::default(), udt_type_script)?.as_u64();
    occupied_capacity
        .checked_add(DEFAULT_MIN_SHUTDOWN_FEE)
        .ok_or_else(|| {
            ProcessingChannelError::InvalidParameter(
                "Minimum acceptor reserved CKB amount overflows".to_string(),
            )
        })
}

pub(crate) fn check_public_channel_udt_type_script_size(
    public: bool,
    udt_type_script: &Option<Script>,
) -> ProcessingChannelResult {
    if !public {
        return Ok(());
    }
    if let Some(udt_type_script) = udt_type_script {
        let script_len = udt_type_script.as_slice().len();
        if script_len > fiber_types::MAX_CHANNEL_ANNOUNCEMENT_UDT_SCRIPT_BYTES {
            return Err(ProcessingChannelError::InvalidParameter(format!(
                "UDT type script size {} exceeds maximum {} bytes for public channels",
                script_len,
                fiber_types::MAX_CHANNEL_ANNOUNCEMENT_UDT_SCRIPT_BYTES,
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn check_open_channel_parameters(
    udt_type_script: &Option<Script>,
    shutdown_script: &Script,
    reserved_ckb_amount: u64,
    funding_fee_rate: u64,
    commitment_fee_rate: u64,
    commitment_delay_epoch: u64,
    max_tlc_number_in_flight: u64,
) -> ProcessingChannelResult {
    if let Some(udt_type_script) = udt_type_script {
        if !check_udt_script(udt_type_script) {
            return Err(ProcessingChannelError::InvalidParameter(format!(
                "Invalid UDT type script: {:?}",
                udt_type_script
            )));
        }
    }

    // reserved_ckb_amount
    let occupied_capacity = occupied_capacity(shutdown_script, udt_type_script)?.as_u64();
    if reserved_ckb_amount < occupied_capacity {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Reserved CKB amount {} is less than {}",
            reserved_ckb_amount, occupied_capacity,
        )));
    }
    let minimum_local_reserved_ckb_amount = minimum_acceptor_reserved_ckb_amount(udt_type_script)?;
    if reserved_ckb_amount
        .checked_add(minimum_local_reserved_ckb_amount)
        .is_none()
    {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Total reserved CKB amount overflows: remote {}, minimum local {}",
            reserved_ckb_amount, minimum_local_reserved_ckb_amount
        )));
    }

    // funding_fee_rate
    if funding_fee_rate < DEFAULT_FEE_RATE {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Funding fee rate is less than {}",
            DEFAULT_FEE_RATE,
        )));
    }
    if funding_fee_rate > MAX_FUNDING_FEE_RATE {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Funding fee rate {} is greater than the maximum {}",
            funding_fee_rate, MAX_FUNDING_FEE_RATE,
        )));
    }

    // commitment_fee_rate
    if commitment_fee_rate < DEFAULT_COMMITMENT_FEE_RATE {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Commitment fee rate is less than {}",
            DEFAULT_COMMITMENT_FEE_RATE,
        )));
    }
    let reserved_fee = reserved_ckb_amount
        .checked_sub(occupied_capacity)
        .ok_or_else(|| {
            ProcessingChannelError::InvalidParameter(format!(
                "Reserved CKB amount {} is less than {}",
                reserved_ckb_amount, occupied_capacity
            ))
        })?;
    check_commitment_reserved_fee(commitment_fee_rate, udt_type_script, reserved_fee)?;
    if commitment_fee_rate > MAX_COMMITMENT_FEE_RATE {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Commitment fee rate {} is greater than the maximum {}",
            commitment_fee_rate, MAX_COMMITMENT_FEE_RATE,
        )));
    }

    // commitment_delay_epoch
    let epoch = EpochNumberWithFraction::from_full_value_unchecked(commitment_delay_epoch);
    if !epoch.is_well_formed() {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Commitment delay epoch {} is not a valid value",
            commitment_delay_epoch,
        )));
    }

    let min = EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1);
    if epoch < min {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Commitment delay epoch {} is less than the minimal value {}",
            epoch, min
        )));
    }

    let max = EpochNumberWithFraction::new(MAX_COMMITMENT_DELAY_EPOCHS, 0, 1);
    if epoch > max {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Commitment delay epoch {} is greater than the maximal value {}",
            epoch, max
        )));
    }

    // max_tlc_number_in_flight
    if max_tlc_number_in_flight > MAX_TLC_NUMBER_IN_FLIGHT {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Max TLC number in flight {} is greater than the system maximal value {}",
            max_tlc_number_in_flight, MAX_TLC_NUMBER_IN_FLIGHT
        )));
    }

    Ok(())
}

pub(crate) fn check_tlc_delta_with_epochs(
    tlc_expiry_delta: u64,
    commitment_delay_epoch: u64,
) -> ProcessingChannelResult {
    if tlc_expiry_delta < MIN_TLC_EXPIRY_DELTA {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "TLC expiry delta is too small, expect larger than {}, got {}",
            MIN_TLC_EXPIRY_DELTA, tlc_expiry_delta
        )));
    }
    if tlc_expiry_delta > MAX_PAYMENT_TLC_EXPIRY_LIMIT {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "TLC expiry delta is too large, expected to be smaller than {}, got {}",
            MAX_PAYMENT_TLC_EXPIRY_LIMIT, tlc_expiry_delta
        )));
    }

    let epochs = EpochNumberWithFraction::from_full_value(commitment_delay_epoch);
    if !epochs.is_well_formed() {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Commitment delay epoch {} is not a valid value",
            commitment_delay_epoch,
        )));
    }

    let min = EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1);
    if epochs < min {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Commitment delay epoch {} is less than the minimal value {}",
            epochs, min
        )));
    }

    let max = EpochNumberWithFraction::new(MAX_COMMITMENT_DELAY_EPOCHS, 0, 1);
    if epochs > max {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "Commitment delay epoch {} is greater than the maximal value {}",
            epochs, max
        )));
    }

    let epoch_delay_milliseconds = tlc_expiry_delay(&epochs);
    if tlc_expiry_delta < epoch_delay_milliseconds {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "TLC expiry delta {} is smaller than 2/3 commitment_delay_epoch delay {}",
            tlc_expiry_delta, epoch_delay_milliseconds
        )));
    }

    Ok(())
}

pub const MAX_TLC_FEE_PROPORTIONAL_MILLIONTHS: u128 = u64::MAX as u128;

pub(crate) fn check_tlc_fee_proportional_millionths(
    tlc_fee_proportional_millionths: u128,
) -> ProcessingChannelResult {
    if tlc_fee_proportional_millionths > MAX_TLC_FEE_PROPORTIONAL_MILLIONTHS {
        return Err(ProcessingChannelError::InvalidParameter(format!(
            "TLC fee proportional millionths {} exceeds maximum allowed value {}",
            tlc_fee_proportional_millionths, MAX_TLC_FEE_PROPORTIONAL_MILLIONTHS
        )));
    }
    Ok(())
}
