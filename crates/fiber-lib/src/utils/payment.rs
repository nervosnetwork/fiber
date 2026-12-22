use crate::invoice::CkbInvoice;
use fiber_types::TlcInfo;
use tracing::debug;

/// Check if the invoice is fulfilled by the tlc set
///
/// # Arguments
///
/// * `invoice` - The invoice to check
/// * `tlc_set` - The tlc set to check
///
/// # Returns
///
/// * `true` if the invoice is fulfilled, `false` otherwise
pub fn is_invoice_fulfilled<'a, I>(invoice: &CkbInvoice, tlcs: I) -> bool
where
    I: IntoIterator<Item = &'a TlcInfo>,
{
    let mut it = tlcs.into_iter();
    let Some(first_tlc) = it.next() else {
        return false;
    };

    // check if total_amount is enough
    let declared_total_amount = first_tlc.total_amount.unwrap_or(first_tlc.amount);

    if declared_total_amount < invoice.amount.unwrap_or_default() {
        return false;
    }

    // The invoice amount is authoritative when present; an inflated payer-declared
    // total must not block invoice fulfillment.
    let total_amount = invoice.amount.unwrap_or(declared_total_amount);

    let mut total_tlc_amount = first_tlc.amount;
    for tlc in it {
        let Some(amount) = total_tlc_amount.checked_add(tlc.amount) else {
            debug!("total TLC amount overflows while checking invoice fulfillment");
            return false;
        };
        total_tlc_amount = amount;
    }

    debug!(
        "checking total_tlc_amount: {}, total_amount: {}",
        total_tlc_amount, total_amount
    );
    total_tlc_amount >= total_amount
}

/// Same as [`is_invoice_fulfilled`], except adds a one-time self-funded JIT reserve
/// credit (in shannons) to the received TLC total for the receiver's first payment.
pub fn is_invoice_fulfilled_with_jit_credit<'a, I>(
    invoice: &CkbInvoice,
    tlcs: I,
    jit_reserve_credit: u64,
) -> bool
where
    I: IntoIterator<Item = &'a TlcInfo>,
{
    if jit_reserve_credit == 0
        || invoice.allow_mpp()
        || invoice
            .amount
            .is_some_and(|amt| amt <= u128::from(jit_reserve_credit))
    {
        return is_invoice_fulfilled(invoice, tlcs);
    }
    let mut it = tlcs.into_iter();
    let Some(first_tlc) = it.next() else {
        return false;
    };
    let credit = u128::from(jit_reserve_credit);
    let Some(declared_total_amount) = first_tlc
        .total_amount
        .unwrap_or(first_tlc.amount)
        .checked_add(if first_tlc.total_amount.is_some() {
            0
        } else {
            credit
        })
    else {
        return false;
    };
    if declared_total_amount < invoice.amount.unwrap_or_default() {
        return false;
    }
    let total_amount = invoice.amount.unwrap_or(declared_total_amount);
    let Some(mut total_tlc_amount) = first_tlc.amount.checked_add(credit) else {
        return false;
    };
    for tlc in it {
        let Some(amount) = total_tlc_amount.checked_add(tlc.amount) else {
            debug!("total TLC amount overflows while checking invoice fulfillment");
            return false;
        };
        total_tlc_amount = amount;
    }
    debug!(
        "checking total_tlc_amount (with jit credit {}): {}, total_amount: {}",
        credit, total_tlc_amount, total_amount
    );
    total_tlc_amount >= total_amount
}
