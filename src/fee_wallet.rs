//! The Fee Sponsor's RGB wallet: the only module that calls rgb-lib.

use std::collections::HashMap;

use rgb_lib::{
    Assignment, ReceiveAmountPolicy, TransferStatus,
    bitcoin::{Transaction, consensus::encode::deserialize_hex},
    wallet::{
        AssetFilter, Online, ReceiveData, RgbWalletOpsOffline, RgbWalletOpsOnline, Transfer,
        TransferScope, Wallet,
    },
};

use crate::{Error, validator::Received};

/// How long after its expiry rgb-lib lets go of an unpaid invoice: the proxy's clock may be behind
/// ours, and it accepts payments until then.
const EXPIRY_MARGIN_SECS: u64 = 300;

/// Confirmations the fee allocation needs before it counts as settled, and the transfer with it.
pub const SETTLE_CONFIRMATIONS: u8 = 1;

pub struct FeeWallet {
    wallet: Wallet,
    online: Online,
    transport_endpoints: Vec<String>,
    /// IDs of the assets accepted as payment
    assets: Vec<String>,
}

impl FeeWallet {
    pub fn new(wallet: Wallet, online: Online, transport_endpoints: Vec<String>) -> Self {
        Self {
            wallet,
            online,
            transport_endpoints,
            assets: vec![],
        }
    }

    /// Accept an asset as payment, to be called at each start. Imports its contract if the wallet
    /// doesn't know it yet, so invoices can name it.
    pub fn accept_asset(&mut self, asset_id: &str, contract_path: &str) -> Result<(), Error> {
        match self
            .wallet
            .import_contract(contract_path.to_string(), vec![])
        {
            Ok(()) | Err(rgb_lib::Error::AssetAlreadyKnown { .. }) => {}
            Err(e) => return Err(e.into()),
        }
        // fails if the contract was of another asset
        self.wallet.get_asset_metadata(asset_id.to_string())?;
        if !self.assets.iter().any(|a| a == asset_id) {
            self.assets.push(asset_id.to_string());
        }
        Ok(())
    }

    /// IDs of the assets accepted as payment.
    pub fn assets(&self) -> &[String] {
        &self.assets
    }

    /// A fresh blinded invoice for at least `amount` of `asset_id`: rgb-lib NACKs less.
    pub fn invoice(
        &mut self,
        asset_id: &str,
        amount: u64,
        expiration_timestamp: u64,
    ) -> Result<ReceiveData, Error> {
        Ok(self.wallet.blind_receive(
            Some(self.online),
            Some(asset_id.to_string()),
            Assignment::Fungible(amount),
            ReceiveAmountPolicy::AtLeast,
            expiration_timestamp,
            self.transport_endpoints.clone(),
            SETTLE_CONFIRMATIONS,
            None,
            None,
        )?)
    }

    /// Validate new consignments (ACK or NACK them) and move transfers along.
    ///
    /// Returns the transfers that could not be refreshed, by recipient ID, e.g. because the
    /// sender's proxy doesn't answer. Our own proxy not answering is not reported: rgb-lib takes it
    /// as no payment yet.
    pub fn refresh(&mut self) -> Result<HashMap<String, Error>, Error> {
        let mut failures: HashMap<i32, rgb_lib::Error> = self
            .wallet
            .refresh(self.online, None, vec![], false)?
            .into_iter()
            .filter_map(|(idx, refreshed)| Some((idx, refreshed.failure?)))
            .collect();
        if failures.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(self
            .wallet
            .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)?
            .into_iter()
            .filter_map(|t| {
                let failure = failures.remove(&t.batch_transfer_idx)?;
                Some((t.recipient_id?, failure.into()))
            })
            .collect())
    }

    /// The transfer of `asset_id` paying the invoice `recipient_id`: filtering by the asset proves
    /// it is of the quoted asset. Found by its `batch_transfer_idx`, since reading all the wallet's
    /// transfers gets slow as they add up.
    pub fn transfer(
        &self,
        asset_id: &str,
        recipient_id: &str,
        batch_transfer_idx: i32,
    ) -> Result<Option<Transfer>, Error> {
        let asset = AssetFilter::Id(asset_id.to_string());
        let scope = TransferScope::BatchTransfer(batch_transfer_idx);
        let transfers = match self.wallet.list_transfers(asset, scope) {
            Err(rgb_lib::Error::BatchTransferNotFound { .. }) => return Ok(None),
            transfers => transfers?,
        };
        Ok(transfers
            .into_iter()
            .find(|t| t.recipient_id.as_deref() == Some(recipient_id)))
    }

    /// Give up on the invoice of `transfer` if nobody can pay it any more, which frees its UTXO slot.
    /// Returns whether it did: if not, e.g. because the proxy doesn't answer, try again later.
    pub fn expire(&mut self, transfer: &Transfer, now: u64) -> Result<bool, Error> {
        // rgb-lib would also fail an invoice that can still be paid: never ask it to
        let payable = transfer
            .expiration_timestamp
            .is_none_or(|expiry| now <= expiry.saturating_add(EXPIRY_MARGIN_SECS));
        // we haven't accepted a payment that waits for its history to be safe either
        let unaccepted = matches!(
            transfer.status,
            TransferStatus::WaitingCounterparty | TransferStatus::WaitingSafeHeight
        );
        if payable || !unaccepted {
            return Ok(false);
        }
        match self.wallet.fail_transfers(
            self.online,
            Some(transfer.batch_transfer_idx),
            false,
            true,
        ) {
            Ok(_) => Ok(true),
            Err(rgb_lib::Error::CannotFailBatchTransfer) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Give up on an invoice that nobody has seen, which frees its UTXO slot.
    pub fn withdraw(&mut self, transfer: &Transfer) -> Result<(), Error> {
        self.wallet
            .fail_transfers(self.online, Some(transfer.batch_transfer_idx), false, true)?;
        Ok(())
    }

    /// Give up on the invoices that `is_known` doesn't know and we haven't accepted a payment for,
    /// as [`FeeWallet::expire`] does. Returns how many, or the first error once it has tried them
    /// all.
    pub fn withdraw_unknown(&mut self, is_known: impl Fn(&str) -> bool) -> Result<usize, Error> {
        let transfers = self
            .wallet
            .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)?;
        let unknown: Vec<Transfer> = transfers
            .into_iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TransferStatus::WaitingCounterparty | TransferStatus::WaitingSafeHeight
                )
            })
            .filter(|t| t.recipient_id.as_deref().is_some_and(|id| !is_known(id)))
            .collect();
        let (mut withdrawn, mut failed) = (0, None);
        for transfer in &unknown {
            match self.withdraw_unaccepted(transfer) {
                Ok(true) => withdrawn += 1,
                Ok(false) => log::warn!("can't withdraw invoice {:?}", transfer.recipient_id),
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        failed.map_or(Ok(withdrawn), Err)
    }

    /// Withdraw an invoice we haven't accepted a payment for. Returns false if rgb-lib won't fail
    /// it although we still haven't, and an error if it accepted the payment meanwhile.
    fn withdraw_unaccepted(&mut self, transfer: &Transfer) -> Result<bool, Error> {
        // rgb-lib refreshes a transfer before failing it, and refuses to fail one that moved on:
        // a payment may arrive, or have its history become safe, just then
        for _ in 0..2 {
            match self.withdraw(transfer) {
                Ok(()) => return Ok(true),
                Err(Error::Rgb(rgb_lib::Error::CannotFailBatchTransfer)) => {}
                Err(e) => return Err(e),
            }
            let status = self
                .wallet
                .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)?
                .into_iter()
                .find(|t| t.batch_transfer_idx == transfer.batch_transfer_idx)
                .map(|t| t.status);
            match status {
                Some(TransferStatus::Failed) => return Ok(true),
                Some(TransferStatus::WaitingCounterparty | TransferStatus::WaitingSafeHeight) => {}
                _ => return Err(Error::PaidWithoutQuote(transfer.recipient_id.clone())),
            }
        }
        Ok(false)
    }

    /// The parent, once every recipient has ACKed and the proxy has released it.
    pub fn released_parent(&self, recipient_id: &str) -> Result<Option<Transaction>, Error> {
        let hex = self
            .wallet
            .get_received_signed_tx(recipient_id.to_string())?;
        hex.map(|h| deserialize_hex(&h).map_err(|e| Error::Child(e.to_string())))
            .transpose()
    }

    pub fn wallet(&self) -> &Wallet {
        &self.wallet
    }

    /// The UTXO slots free for new invoices, and how many there are in all. As rgb-lib counts
    /// them for a blind receive: a UTXO takes invoices until it holds `max_allocations_per_utxo`.
    /// It also skips UTXOs with an outgoing transfer under way, which we never have.
    pub fn free_slots(&mut self) -> Result<(u64, u64), Error> {
        let per_utxo = u64::from(self.wallet.get_wallet_data().max_allocations_per_utxo);
        let unspents = self.wallet.list_unspents(None, false, true)?;
        let colored = unspents
            .iter()
            .filter(|u| u.utxo.colorable && u.utxo.exists);
        let (mut free, mut total) = (0, 0);
        for unspent in colored {
            let taken = unspent.rgb_allocations.len() as u64 + u64::from(unspent.pending_blinded);
            free += per_utxo.saturating_sub(taken);
            total += per_utxo;
        }
        Ok((free, total))
    }
}

/// What a transfer paid.
pub fn received(transfer: &Transfer) -> Received {
    Received {
        amount: transfer
            .assignments
            .iter()
            .map(|a| match a {
                Assignment::Fungible(amt) => *amt,
                _ => 0,
            })
            .sum(),
        txid: transfer.txid.as_ref().and_then(|t| t.parse().ok()),
    }
}

pub fn is_failed(transfer: &Transfer) -> bool {
    transfer.status == TransferStatus::Failed
}

/// Whether a payment has arrived, even one we refused: rgb-lib marks the proxy it came through.
pub fn has_payment(transfer: &Transfer) -> bool {
    transfer.transport_endpoints.iter().any(|e| e.used)
}

/// Whether we have accepted the payment, and the transfer hasn't failed.
pub fn is_accepted(transfer: &Transfer) -> bool {
    matches!(
        transfer.status,
        TransferStatus::WaitingBroadcast
            | TransferStatus::WaitingConfirmations
            | TransferStatus::Settled
    )
}

pub fn is_settled(transfer: &Transfer) -> bool {
    transfer.status == TransferStatus::Settled
}
