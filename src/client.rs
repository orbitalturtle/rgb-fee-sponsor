//! The wallet side, as the rgb-sdk-core sponsor client and rgb-node-api will do it: size the
//! parent with a dry run, get a quote, add the Fee Sponsor as a recipient, send with fee rate 0.

use rgb_lib::{Assignment, bitcoin::Psbt, wallet::Recipient};

use crate::{Error, Quote};

/// Upper bound on the witness of one signed input, in vbytes (P2WPKH, larger than P2TR key path).
pub const MAX_WITNESS_VB_PER_INPUT: u64 = 28;

/// Upper bound on the signed vsize of the parent a dry-run PSBT describes.
pub fn estimate_parent_vsize(psbt: &Psbt) -> u64 {
    // the segwit marker and flag add half a vbyte, rounded up
    psbt.unsigned_tx.vsize() as u64
        + 1
        + MAX_WITNESS_VB_PER_INPUT * psbt.unsigned_tx.input.len() as u64
}

/// The Fee Sponsor as a recipient of the send, from the quote's invoice. Fails if the invoice asks
/// for something else than the quote shows.
pub fn sponsor_recipient(quote: &Quote) -> Result<Recipient, Error> {
    let invoice = quote.invoice.invoice_data();
    if invoice.recipient_id != quote.quote_id {
        return Err(Error::QuoteMismatch("ID"));
    }
    if invoice.asset_id.as_deref() != Some(quote.asset_id.as_str()) {
        return Err(Error::QuoteMismatch("asset"));
    }
    if invoice.assignment != Assignment::Fungible(quote.fee_amount) {
        return Err(Error::QuoteMismatch("amount"));
    }
    if invoice.expiration_timestamp != Some(quote.expires_at) {
        return Err(Error::QuoteMismatch("expiry"));
    }
    Ok(Recipient {
        recipient_id: invoice.recipient_id,
        witness_data: None,
        assignment: invoice.assignment,
        transport_endpoints: invoice.transport_endpoints,
        public_key: invoice.public_key,
        encryption: invoice.encryption,
        expiration_timestamp: invoice.expiration_timestamp,
    })
}
