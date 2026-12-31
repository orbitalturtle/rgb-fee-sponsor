//! The core loop: quote, wait for the released parent, check it, fund and submit the package,
//! follow it until the transfer settles.

use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

use rgb_lib::{
    TransferStatus,
    bitcoin::{Address, Amount, Network, ScriptBuf, Transaction, TxOut, Txid},
    wallet::{Invoice, Transfer},
};

use crate::{
    Error,
    child::{build_child, build_reclaim, build_topup},
    fee_wallet::{self, FeeWallet},
    pool::{Coin, Pool},
    pricing::{CHILD_VSIZE, Pricing, RECLAIM_VSIZE, TOPUP_TX_VSIZE, TOPUP_VSIZE, package_sats},
    rpc::BitcoindRpc,
    store::Store,
    validator::{Reject, check_parent},
};

/// rgb-lib NACKs a payment if the sender's proxy keeps the signed parent for less time than this
/// after the operation expires (its `MIN_SENDER_RETENTION_GRACE_SECS`, which isn't public).
pub const MIN_RETENTION_GRACE_SECS: u64 = 24 * 3600;

/// The longest grace a sender's proxy may have. Beyond it, a TX that is never released would hold
/// a UTXO slot of ours for that long, since our wallet can't fail the transfer before. Not
/// enforced yet: rgb-lib has no such check.
pub const MAX_RETENTION_GRACE_SECS: u64 = 2 * MIN_RETENTION_GRACE_SECS;

/// How long after a quote the Fee Sponsor may still submit its package. The broadcast deadline is
/// always later than [`MIN_RETENTION_GRACE_SECS`]. The hour less leaves time to confirm.
pub const SUBMIT_WINDOW_SECS: u64 = MIN_RETENTION_GRACE_SECS - 3600;

/// How long after the deadline to submit a package we take its coin back: the earliest that others
/// may fail the transfer (see [`SUBMIT_WINDOW_SECS`]).
const RECLAIM_DELAY_SECS: u64 = 3600;

/// What a child leaves of its coin, above the dust limit.
const MIN_CHANGE_SATS: u64 = 1_000;

/// The Fee Sponsor's answer to a quote request: everything the wallet needs to add it as a
/// recipient.
#[derive(Debug, Clone)]
pub struct Quote {
    /// the invoice's recipient ID, which also identifies the transfer
    pub quote_id: String,
    pub asset_id: String,
    /// asset units to pay the Fee Sponsor
    pub fee_amount: u64,
    /// the Fee Sponsor's own invoice, for `fee_amount` of `asset_id`. Not the invoice of the
    /// recipient the sender is paying: the sender pays both in the same transaction
    pub invoice: Invoice,
    /// the parent may not be larger than this
    pub max_vsize: u64,
    /// UNIX timestamp in seconds, the same as the invoice's expiry
    pub expires_at: u64,
    /// sats our child also sends the sender, priced into `fee_amount`
    pub topup: Option<Topup>,
    /// see [`QuoteRequest::client_ref`]
    pub client_ref: Option<String>,
}

/// Sats the Fee Sponsor sends the sender with a transfer, for its later ones: they fund the outputs
/// of witness invoices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topup {
    pub sats: u64,
    pub script_pubkey: ScriptBuf,
}

impl Topup {
    fn output(&self) -> TxOut {
        TxOut {
            value: Amount::from_sat(self.sats),
            script_pubkey: self.script_pubkey.clone(),
        }
    }
}

/// A wallet's request for a quote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteRequest {
    pub asset_id: String,
    /// the largest size the signed parent can have
    pub vsize: u64,
    pub topup: Option<TopupRequest>,
    /// the wallet's random reference for the transfer: a repeat with it gets the same quote back
    pub client_ref: Option<String>,
}

/// A top-up as a wallet asks for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopupRequest {
    pub sats: u64,
    pub address: String,
}

/// Where a sponsored transfer is. [`Report`] has the finer states that the API shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    /// waiting for the payment and the released parent
    Quoted,
    /// rgb-lib failed the transfer: we refused the payment (e.g. underpaid, wrong asset, invalid
    /// consignment), or another recipient didn't accept theirs in time
    Failed,
    /// nobody paid before the quote expired, or we couldn't submit the parent in time
    Expired,
    /// the released parent failed a check, or the sender spent its inputs elsewhere: not paid for
    Unpaid(String),
    /// `child_txid` changes whenever the fee is raised
    Submitted { parent_txid: Txid, child_txid: Txid },
    /// Somebody else, e.g. the sender, submitted the parent with a child of their own before we
    /// did. We follow it rather than submit ours: our fee is an output of the parent, so we receive
    /// it whichever child gets the parent mined. The API shows it as `submitted`, with no child.
    SubmittedByOthers { parent_txid: Txid },
    /// `child_txid` is `None` if somebody else's child paid for the parent
    Confirmed {
        parent_txid: Txid,
        child_txid: Option<Txid>,
    },
    Settled {
        parent_txid: Txid,
        child_txid: Option<Txid>,
    },
}

impl TransferState {
    fn is_final(&self) -> bool {
        match self {
            Self::Quoted
            | Self::Submitted { .. }
            | Self::SubmittedByOthers { .. }
            | Self::Confirmed { .. } => false,
            Self::Failed | Self::Expired | Self::Unpaid(_) | Self::Settled { .. } => true,
        }
    }
}

/// How far the payment got. Goes on from here once its transfer is no longer `Quoted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Progress {
    /// no payment yet
    Quoted,
    /// the consignment has recent history: rgb-lib accepts it once that has enough confirmations
    Received,
    /// we accepted the payment, and wait for the other recipients
    Acked,
    /// we have the parent
    Released,
    /// the wallet gave the quote back before paying it
    Cancelled,
    /// the nodes dropped our package, and it was too late to submit it again
    Dropped,
}

impl Progress {
    /// As the API names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Quoted => "quoted",
            Self::Received => "received",
            Self::Acked => "acked",
            Self::Released => "released",
            Self::Cancelled => "cancelled",
            Self::Dropped => "dropped",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let all = [
            Self::Quoted,
            Self::Received,
            Self::Acked,
            Self::Released,
            Self::Cancelled,
            Self::Dropped,
        ];
        all.into_iter().find(|p| p.name() == name)
    }

    /// Why a transfer that got this far expired.
    fn expiry_reason(self) -> &'static str {
        match self {
            Self::Quoted | Self::Received => "not paid in time",
            Self::Acked => "another recipient refused, or didn't accept in time",
            Self::Released => "not broadcast in time",
            Self::Cancelled => "cancelled",
            Self::Dropped => "dropped, and too late to submit again",
        }
    }
}

/// Where a transfer is, as the API reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// a state of the protocol
    pub state: &'static str,
    /// whether the signed parent was released: others may have it too, and it never expires
    pub released: bool,
    /// the parent
    pub txid: Option<Txid>,
    /// our child, if it is the one that pays
    pub child_txid: Option<Txid>,
    /// what our child pays, in sat/vB
    pub fee_rate: Option<u64>,
    /// confirmations of the parent, once submitted. No longer counted once settled
    pub confirmations: Option<u64>,
    /// why the Fee Sponsor didn't pay, or the transfer expired
    pub reason: Option<String>,
    /// the TX that sends the top-up: our child, or one of its own if somebody else's child paid
    pub topup_txid: Option<Txid>,
}

#[derive(Clone)]
pub(crate) struct Entry {
    pub quote: Quote,
    /// where our RGB wallet keeps the transfer
    pub batch_transfer_idx: i32,
    /// UNIX timestamp in seconds. Never submit later
    pub submit_by: u64,
    pub state: TransferState,
    /// UNIX timestamp in seconds, once the state is final
    pub finished_at: Option<u64>,
    pub progress: Progress,
    /// the parent, once we know of it
    pub txid: Option<Txid>,
    /// sat/vB the confirmed child paid
    pub fee_rate: Option<u64>,
    /// sat/vB the quote was priced at. Its child gets a coin that can pay at least this
    pub quoted_fee_rate: u64,
    /// confirmations of the parent
    pub confirmations: u64,
    /// asset units we received, once settled
    pub received_amount: Option<u64>,
    /// the fee our confirmed child paid
    pub paid_sats: Option<u64>,
    /// the package sent to the node, which may or may not have accepted it, e.g. if its reply was
    /// lost
    pub package: Option<Package>,
    /// the TX that sends the top-up on its own, and the coin it spends, which stays reserved until
    /// the TX confirms
    pub topup_sent: Option<(Transaction, Option<Coin>)>,
}

impl Entry {
    fn set_state(&mut self, state: TransferState) {
        self.finished_at = state.is_final().then(now);
        if let TransferState::Submitted { parent_txid, .. }
        | TransferState::Confirmed { parent_txid, .. }
        | TransferState::Settled { parent_txid, .. } = &state
        {
            self.txid = Some(*parent_txid);
            // also if it confirmed before it was released to us
            self.progress = Progress::Released;
        }
        if let TransferState::SubmittedByOthers { parent_txid } = &state {
            self.txid = Some(*parent_txid);
        }
        // a reorg took our child out again
        if !matches!(
            state,
            TransferState::Confirmed { .. } | TransferState::Settled { .. } | TransferState::Failed
        ) {
            self.paid_sats = None;
        }
        self.state = state;
    }

    pub fn report(&self) -> Report {
        let mut report = Report {
            state: "",
            released: matches!(self.progress, Progress::Released | Progress::Dropped),
            txid: self.txid,
            child_txid: None,
            fee_rate: None,
            confirmations: None,
            reason: None,
            topup_txid: None,
        };
        if self.quote.topup.is_some() {
            // sent on its own, our children leave it out
            let sent = self.topup_sent.as_ref().map(|(tx, _)| tx.compute_txid());
            report.topup_txid = sent.or(match &self.state {
                TransferState::Submitted { child_txid, .. } => Some(*child_txid),
                TransferState::Confirmed { child_txid, .. }
                | TransferState::Settled { child_txid, .. } => *child_txid,
                _ => None,
            });
        }
        report.state = match &self.state {
            TransferState::Quoted => self.progress.name(),
            // once we have accepted the payment, only the others or the deadline can fail it
            TransferState::Failed => match self.progress {
                Progress::Quoted | Progress::Received | Progress::Cancelled => {
                    report.reason = Some("too low, of another asset or invalid".to_string());
                    "nacked"
                }
                Progress::Acked | Progress::Released | Progress::Dropped => {
                    report.reason = Some(self.progress.expiry_reason().to_string());
                    "expired"
                }
            },
            TransferState::Expired => {
                report.reason = Some(self.progress.expiry_reason().to_string());
                "expired"
            }
            TransferState::Unpaid(reason) => {
                report.reason = Some(reason.clone());
                "unpaid"
            }
            TransferState::SubmittedByOthers { .. } => {
                report.confirmations = Some(0);
                "submitted"
            }
            TransferState::Submitted { child_txid, .. } => {
                report.child_txid = Some(*child_txid);
                report.fee_rate = self.package.as_ref().and_then(|p| p.fee_rate(child_txid));
                report.confirmations = Some(0);
                "submitted"
            }
            TransferState::Confirmed { child_txid, .. }
            | TransferState::Settled { child_txid, .. } => {
                report.child_txid = *child_txid;
                report.fee_rate = self.fee_rate;
                report.confirmations = Some(self.confirmations);
                match self.state {
                    TransferState::Settled { .. } => "settled",
                    _ => "confirmed",
                }
            }
        };
        report
    }
}

#[derive(Clone)]
pub(crate) struct Package {
    pub parent: Transaction,
    /// stays reserved, so that no other child spends it meanwhile
    pub coin: Coin,
    /// each pays a higher fee than the one before and replaces it
    pub children: Vec<Child>,
}

impl Package {
    /// What its child `txid` pays, in sat/vB.
    fn fee_rate(&self, txid: &Txid) -> Option<u64> {
        let child = self.children.iter().find(|c| c.tx.compute_txid() == *txid);
        child.map(|c| c.fee_rate)
    }

    /// The fee its child `txid` pays, in sats.
    fn fee_sats(&self, txid: &Txid) -> Option<u64> {
        let child = self
            .children
            .iter()
            .find(|c| c.tx.compute_txid() == *txid)?;
        let anchor = self.parent.output.last().map_or(Amount::ZERO, |o| o.value);
        let spent: Amount = child.tx.output.iter().map(|o| o.value).sum();
        Some((self.coin.value + anchor).to_sat() - spent.to_sat())
    }

    /// The highest fee rate the coin can pay, in sat/vB, after `topup`.
    fn max_fee_rate(&self, topup: Option<&Topup>) -> u64 {
        let sats = self.coin.value.to_sat().saturating_sub(MIN_CHANGE_SATS);
        let sats = sats.saturating_sub(topup.map_or(0, |t| t.sats));
        let topup_vsize = if topup.is_some() { TOPUP_VSIZE } else { 0 };
        sats / (self.parent.vsize() as u64 + CHILD_VSIZE + topup_vsize)
    }
}

#[derive(Clone)]
pub(crate) struct Child {
    pub tx: Transaction,
    /// sat/vB it pays for the package
    pub fee_rate: u64,
}

pub struct Sponsor {
    /// what a quote costs, and the largest parent to quote for
    pricing: Pricing,
    /// how long a quote and its invoice are valid
    quote_ttl_secs: u64,
    /// how long after a quote its package may be submitted, see [`SUBMIT_WINDOW_SECS`]
    submit_window_secs: u64,
    /// the Fee Sponsor's RGB wallet: issues the invoices and receives the fees in the asset
    wallet: FeeWallet,
    /// the Fee Sponsor's BTC wallet: the coins that pay for the children
    pool: Pool,
    /// the Fee Sponsor's own Bitcoin Core node: looks up coins and inputs, submits packages and
    /// follows their confirmations
    bitcoind_rpc: BitcoindRpc,
    /// where the quotes and the pool's split are kept over a restart
    store: Store,
    /// the open transfers and the recently finished ones, by quote ID. Change them with `update`
    quotes: HashMap<String, Entry>,
}

impl Sponsor {
    /// Goes on with what is in `store`, which belongs to `wallet` and `pool`.
    pub fn new(
        pricing: Pricing,
        quote_ttl_secs: u64,
        submit_window_secs: u64,
        wallet: FeeWallet,
        mut pool: Pool,
        bitcoind_rpc: BitcoindRpc,
        mut store: Store,
    ) -> Result<Self, Error> {
        let entries = store.load()?;
        let packages = entries
            .iter()
            .filter_map(|e| Some(e.package.as_ref()?.coin));
        let topups = entries.iter().filter_map(|e| e.topup_sent.as_ref()?.1);
        let coins = packages.chain(topups);
        pool.restore(coins, store.load_split()?);
        let entries = entries.into_iter();
        let mut sponsor = Self {
            pricing,
            quote_ttl_secs,
            submit_window_secs,
            wallet,
            pool,
            bitcoind_rpc,
            store,
            quotes: entries.map(|e| (e.quote.quote_id.clone(), e)).collect(),
        };
        // if we stopped after making an invoice and before saving its quote, nobody has seen it
        let quotes = &sponsor.quotes;
        // a payment to it would be taken, and nothing submitted, so we don't start while one can
        // still be paid
        let withdrawn = sponsor
            .wallet
            .withdraw_unknown(|id| quotes.contains_key(id))
            .inspect_err(|_| log::error!("can't withdraw the invoices without a quote"))?;
        if withdrawn > 0 {
            log::info!("withdrew {withdrawn} invoices without a quote");
        }
        Ok(sponsor)
    }

    /// Change a transfer: in the database first, and not at all if that fails.
    fn update(&mut self, id: &str, change: impl FnOnce(&mut Entry)) -> Result<(), Error> {
        let mut entry = self.quotes[id].clone();
        change(&mut entry);
        self.store.save(&entry)?;
        self.quotes.insert(id.to_string(), entry);
        Ok(())
    }

    pub fn wallet(&mut self) -> &mut FeeWallet {
        &mut self.wallet
    }

    pub fn pool(&mut self) -> &mut Pool {
        &mut self.pool
    }

    /// Set the market's fee rate, in sat/vB: for new quotes, and to raise the fee of packages that
    /// wait for a block.
    pub fn set_fee_rate(&mut self, fee_rate: u64) {
        self.pricing.fee_rate = fee_rate;
    }

    /// Split a large coin of the pool if it runs out of coins, to be called now and then: it reads
    /// the node's whole UTXO set.
    pub fn refill_pool(&mut self) -> Result<Option<Txid>, Error> {
        // no quote waits for it, so it can wait for fees to drop
        let fee_rate = self.pricing.fee_rate.min(self.pricing.max_fee_rate);
        self.pool
            .refill(&self.bitcoind_rpc, &mut self.store, fee_rate)
    }

    /// Refuse a quote that we would never give.
    pub fn check_request(&self, asset_id: &str, parent_vsize: u64) -> Result<(), Error> {
        if !self.wallet.assets().iter().any(|a| a == asset_id) {
            return Err(Error::AssetNotAccepted(asset_id.to_string()));
        }
        self.pricing.check_parent_vsize(parent_vsize)
    }

    /// Whether we can sponsor a parent of `parent_vsize` right now, and if not, why. Never reads
    /// the node's whole UTXO set, as [`Sponsor::quote`] can.
    pub fn check_ready(
        &mut self,
        parent_vsize: u64,
        topup: Option<&TopupRequest>,
    ) -> Result<(), Error> {
        // an invalid top-up is the wallet's error, not a lack of coins
        let topup = topup.map(|t| self.check_topup(t)).transpose()?;
        self.pricing.check_fee_rate()?;
        let coin_value = self.coin_value(parent_vsize, topup.as_ref());
        if !self.pool.has_known_coin(&self.bitcoind_rpc, coin_value)? {
            return Err(Error::NoFunds(coin_value.to_sat()));
        }
        enough_coins(
            &self.pricing,
            &self.pool,
            self.quotes.values(),
            coin_value,
            now(),
        )
        .map_err(|largest| Error::NoFunds(largest.to_sat()))
    }

    /// Take back a quote that its sender never got.
    pub fn withdraw(&mut self, quote: &Quote) -> Result<(), Error> {
        let Some(entry) = self.quotes.get(&quote.quote_id).cloned() else {
            return Ok(());
        };
        self.withdraw_entry(&entry)?;
        self.quotes.remove(&quote.quote_id);
        Ok(())
    }

    fn withdraw_entry(&mut self, entry: &Entry) -> Result<(), Error> {
        if let Some(transfer) = self.transfer(entry)? {
            self.wallet.withdraw(&transfer)?;
        }
        self.store.remove(&entry.quote.quote_id)
    }

    /// The transfer of `entry` in our RGB wallet.
    fn transfer(&self, entry: &Entry) -> Result<Option<Transfer>, Error> {
        let quote = &entry.quote;
        self.wallet
            .transfer(&quote.asset_id, &quote.quote_id, entry.batch_transfer_idx)
    }

    /// Forget the transfers that reached a final state at least `keep_secs` ago. They stay in the
    /// database.
    pub fn forget_finished(&mut self, keep_secs: u64) {
        let now = now();
        self.quotes.retain(|_, e| {
            // until the top-up sent on its own confirms, or an expired package can't, since they hold a
            // coin, and until a top-up we owe is sent
            let holds_coin = matches!(e.topup_sent, Some((_, Some(_)))) || e.package.is_some();
            holds_coin
                || owes_topup(e)
                || e.finished_at
                    .is_none_or(|at| now < at.saturating_add(keep_secs))
        });
    }

    /// How many of the pool's coins no transfer counts against yet (see [`enough_coins`]), and how
    /// many it aims for.
    pub fn free_coins(&self) -> (u64, u64) {
        let (counted, largest) =
            counted_against_coins(&self.pricing, self.quotes.values(), Amount::ZERO, now());
        let free = self.pool.count_known(largest).saturating_sub(counted);
        (free as u64, self.pool.target().coins as u64)
    }

    /// See [`FeeWallet::free_slots`].
    pub fn free_slots(&mut self) -> Result<(u64, u64), Error> {
        self.wallet.free_slots()
    }

    pub fn pricing(&self) -> &Pricing {
        &self.pricing
    }

    pub fn network(&self) -> Network {
        self.pool.network()
    }

    /// How long a quote is valid.
    pub fn quote_ttl_secs(&self) -> u64 {
        self.quote_ttl_secs
    }

    /// IDs of the assets accepted as payment.
    pub fn assets(&self) -> &[String] {
        self.wallet.assets()
    }

    /// Quote the fee for a parent of `parent_vsize`. The sender's wallet gets the size by building
    /// the send without signing, saving or reserving anything (`send_begin` with `dry_run`).
    ///
    /// Fails if the pool has no coin free that could pay for it now. The coin isn't reserved, or
    /// quotes that nobody pays would use up the pool.
    pub fn quote(&mut self, asset_id: &str, parent_vsize: u64) -> Result<Quote, Error> {
        self.quote_topup(asset_id, parent_vsize, None)
    }

    /// Like [`Sponsor::quote`], with our child also sending the sender `topup`.
    pub fn quote_topup(
        &mut self,
        asset_id: &str,
        parent_vsize: u64,
        topup: Option<&TopupRequest>,
    ) -> Result<Quote, Error> {
        self.quote_request(&QuoteRequest {
            asset_id: asset_id.to_string(),
            vsize: parent_vsize,
            topup: topup.cloned(),
            client_ref: None,
        })
    }

    /// The quote an earlier request with the same `client_ref` got, while it is valid and not
    /// cancelled. Fails if that request had other params.
    pub fn repeated(&self, request: &QuoteRequest) -> Result<Option<Quote>, Error> {
        let Some(client_ref) = &request.client_ref else {
            return Ok(None);
        };
        let now = now();
        let Some(entry) = self.quotes.values().find(|e| {
            e.quote.client_ref.as_ref() == Some(client_ref)
                && now < e.quote.expires_at
                && e.progress != Progress::Cancelled
        }) else {
            return Ok(None);
        };
        let quote = &entry.quote;
        let topup = request.topup.as_ref().map(|t| self.check_topup(t));
        let topup = topup.transpose().map_err(|_| Error::ClientRefMismatch)?;
        if quote.asset_id != request.asset_id
            || quote.max_vsize != request.vsize
            || quote.topup != topup
        {
            return Err(Error::ClientRefMismatch);
        }
        Ok(Some(quote.clone()))
    }

    /// The client_refs of the quotes that [`Sponsor::repeated`] may give again.
    pub fn client_refs(&self) -> HashSet<String> {
        let now = now();
        let live = self
            .quotes
            .values()
            .filter(|e| now < e.quote.expires_at && e.progress != Progress::Cancelled);
        live.filter_map(|e| e.quote.client_ref.clone()).collect()
    }

    /// A new quote for `request`. See [`Sponsor::quote`].
    pub fn quote_request(&mut self, request: &QuoteRequest) -> Result<Quote, Error> {
        let (asset_id, parent_vsize) = (request.asset_id.as_str(), request.vsize);
        self.check_request(asset_id, parent_vsize)?;
        let topup = request.topup.as_ref();
        let topup = topup.map(|t| self.check_topup(t)).transpose()?;
        self.pricing.check_fee_rate()?;
        let coin_value = self.coin_value(parent_vsize, topup.as_ref());
        if !self.pool.has_coin(&self.bitcoind_rpc, coin_value)? {
            return Err(Error::NoFunds(coin_value.to_sat()));
        }
        let fee_amount = self
            .pricing
            .asset_fee(parent_vsize, topup.as_ref().map(|t| t.sats));
        let quoted_at = now();
        let expires_at = quoted_at + self.quote_ttl_secs;
        let data = self.wallet.invoice(asset_id, fee_amount, expires_at)?;
        let quote = Quote {
            quote_id: data.recipient_id.clone(),
            asset_id: asset_id.to_string(),
            fee_amount,
            invoice: Invoice::new(data.invoice)?,
            max_vsize: parent_vsize,
            expires_at,
            topup,
            client_ref: request.client_ref.clone(),
        };
        let entry = Entry {
            quote: quote.clone(),
            batch_transfer_idx: data.batch_transfer_idx,
            submit_by: quoted_at + self.submit_window_secs,
            state: TransferState::Quoted,
            finished_at: None,
            progress: Progress::Quoted,
            txid: None,
            fee_rate: None,
            quoted_fee_rate: self.pricing.fee_rate,
            confirmations: 0,
            received_amount: None,
            paid_sats: None,
            package: None,
            topup_sent: None,
        };
        if let Err(e) = self.store.save(&entry) {
            if let Err(e) = self.withdraw_entry(&entry) {
                log::warn!("withdrawing quote {}: {e}", quote.quote_id);
            }
            return Err(e);
        }
        self.quotes.insert(quote.quote_id.clone(), entry);
        Ok(quote)
    }

    /// Give back a quote that won't be paid: fails its invoice, which frees its UTXO slot. Only
    /// while no payment has arrived. Cancelling again does nothing.
    pub fn cancel(&mut self, quote_id: &str) -> Result<(), Error> {
        let entry = self.quotes.get(quote_id);
        let entry = entry.ok_or_else(|| Error::UnknownQuote(quote_id.to_string()))?;
        // cancelled already, or ended before it was paid: nothing to undo
        let ended = matches!(
            entry.state,
            TransferState::Expired | TransferState::Failed | TransferState::Unpaid(_)
        );
        if entry.progress == Progress::Cancelled || (ended && entry.progress == Progress::Quoted) {
            return Ok(());
        }
        let in_use = || Error::QuoteInUse(quote_id.to_string());
        if entry.state != TransferState::Quoted || entry.progress != Progress::Quoted {
            return Err(in_use());
        }
        let transfer = self.transfer(entry)?;
        // unless an earlier try failed it but couldn't save that
        if let Some(transfer) = transfer.filter(|t| !is_withdrawn(t)) {
            // a payment may have arrived since the last pass
            if transfer.status != TransferStatus::WaitingCounterparty {
                return Err(in_use());
            }
            // rgb-lib refreshes it first, and refuses if the payment arrives just then
            match self.wallet.withdraw(&transfer) {
                Err(Error::Rgb(rgb_lib::Error::CannotFailBatchTransfer)) => return Err(in_use()),
                withdrawn => withdrawn?,
            }
        }
        self.update(quote_id, |e| {
            e.progress = Progress::Cancelled;
            e.set_state(TransferState::Expired);
        })
    }

    /// Check the top-up a wallet asks for before we quote it: the address must be valid on our
    /// network, and the amount between the address's dust limit and `max_topup_sats`. Otherwise the
    /// wallet gets an invalid-field error naming which one.
    fn check_topup(&self, request: &TopupRequest) -> Result<Topup, Error> {
        let invalid = |field, reason: String| Error::InvalidTopup { field, reason };
        let address = Address::from_str(&request.address)
            .map_err(|e| invalid("topup_address", e.to_string()))?
            .require_network(self.pool.network())
            .map_err(|e| invalid("topup_address", e.to_string()))?;
        let script_pubkey = address.script_pubkey();
        let min = script_pubkey.minimal_non_dust().to_sat();
        let max = self.pricing.max_topup_sats;
        if !(min..=max).contains(&request.sats) {
            let reason = format!("{} sats, not between {min} and {max}", request.sats);
            return Err(invalid("topup_sats", reason));
        }
        Ok(Topup {
            sats: request.sats,
            script_pubkey,
        })
    }

    pub fn status(&self, quote_id: &str) -> Result<&TransferState, Error> {
        self.quotes
            .get(quote_id)
            .map(|e| &e.state)
            .ok_or_else(|| Error::UnknownQuote(quote_id.to_string()))
    }

    /// Where a transfer is. `None` if we don't know the quote.
    pub fn report(&self, quote_id: &str) -> Option<Report> {
        self.quotes.get(quote_id).map(Entry::report)
    }

    /// Where every transfer is, by quote ID.
    pub fn reports(&self) -> HashMap<String, Report> {
        let reports = self.quotes.iter();
        reports.map(|(id, e)| (id.clone(), e.report())).collect()
    }

    /// One pass of the loop over every open transfer, to be called repeatedly.
    ///
    /// Returns the quotes that failed to refresh or advance and why: they don't hold up the others, and are
    /// tried again at the next pass.
    pub fn tick(&mut self) -> Result<HashMap<String, Error>, Error> {
        let mut errors = self.wallet.refresh()?;
        let ids: Vec<String> = self.quotes.keys().cloned().collect();
        for id in ids {
            let advanced = self.advance(&id).and_then(|state| match state {
                Some(state) if state != self.quotes[&id].state => {
                    self.update(&id, |e| e.set_state(state))
                }
                _ => Ok(()),
            });
            let counted = self.count_confirmations(&id);
            let topped_up = self.send_topup(&id);
            if let Err(e) = advanced.and(counted).and(topped_up) {
                errors.insert(id, e);
            }
        }
        Ok(errors)
    }

    /// Look up the confirmations of a parent that confirmed but hasn't settled.
    fn count_confirmations(&mut self, id: &str) -> Result<(), Error> {
        if let TransferState::Confirmed { parent_txid, .. } = self.quotes[id].state {
            let confirmations = self.bitcoind_rpc.tx_confirmations(&parent_txid)?;
            let confirmations = confirmations.unwrap_or(0);
            if confirmations != self.quotes[id].confirmations {
                self.update(id, |e| e.confirmations = confirmations)?;
            }
        }
        Ok(())
    }

    /// Send the top-up on its own once somebody else's child got the parent mined without it, and
    /// again if the node dropped it. Once sent, it is followed until it confirms whatever happens to
    /// the parent, e.g. a reorg, and our children leave it out.
    fn send_topup(&mut self, id: &str) -> Result<(), Error> {
        let entry = &self.quotes[id];
        let Some(topup) = entry.quote.topup.as_ref().map(Topup::output) else {
            return Ok(());
        };
        // and only once our wallet has the fee: it may have refused the payment
        let without_ours = matches!(
            entry.state,
            TransferState::Settled {
                child_txid: None,
                ..
            }
        );
        match entry.topup_sent.clone() {
            None if without_ours => {}
            None | Some((_, None)) => return Ok(()),
            Some((tx, Some(coin))) => {
                match self.bitcoind_rpc.tx_confirmations(&tx.compute_txid())? {
                    Some(0) => {}
                    Some(_) => {
                        self.update(id, |e| e.topup_sent = Some((tx, None)))?;
                        self.pool.spent(&coin);
                    }
                    None => self.bitcoind_rpc.send_raw_transaction(&tx)?,
                }
                return Ok(());
            }
        }
        let fee = self.topup_fee();
        let min = topup.value + fee + Amount::from_sat(MIN_CHANGE_SATS);
        let coin = self.pool.take(&self.bitcoind_rpc, min, min)?;
        let tx = match build_topup(&coin, &self.pool, &topup, fee) {
            Ok(tx) => tx,
            Err(e) => {
                self.pool.release(&coin);
                return Err(e);
            }
        };
        // saved before sending, in case the reply is lost or we stop
        if let Err(e) = self.update(id, |e| e.topup_sent = Some((tx.clone(), Some(coin)))) {
            self.pool.release(&coin);
            return Err(e);
        }
        self.bitcoind_rpc.send_raw_transaction(&tx)
    }

    fn advance(&mut self, id: &str) -> Result<Option<TransferState>, Error> {
        let entry = &self.quotes[id];
        let quote = entry.quote.clone();
        match entry.state.clone() {
            TransferState::Quoted => {
                if let Some(submitted) = self.resolve_package(id)? {
                    return Ok(Some(submitted));
                }
                let Some(transfer) = self.transfer(&self.quotes[id])? else {
                    return Ok(None);
                };
                let entry = &self.quotes[id];
                let txid = fee_wallet::received(&transfer).txid.or(entry.txid);
                let progress = match transfer.status {
                    TransferStatus::WaitingSafeHeight => Progress::Received,
                    TransferStatus::WaitingBroadcast => Progress::Acked,
                    TransferStatus::WaitingConfirmations => Progress::Released,
                    _ => entry.progress,
                };
                if (txid, progress) != (entry.txid, entry.progress) {
                    self.update(id, |e| (e.txid, e.progress) = (txid, progress))?;
                }
                if is_withdrawn(&transfer) {
                    // we stopped before saving that. Before the expiry, only `cancel` does it
                    let cancelled = now() < quote.expires_at;
                    self.update(id, |e| {
                        if cancelled {
                            e.progress = Progress::Cancelled;
                        }
                        e.set_state(TransferState::Expired);
                    })?;
                    return Ok(None);
                }
                if fee_wallet::is_failed(&transfer) {
                    return Ok(Some(TransferState::Failed));
                }
                let Some(parent) = self.wallet.released_parent(id)? else {
                    // somebody else may have broadcast it before it was released to us, e.g. the
                    // sender, who has it from the start
                    if fee_wallet::is_accepted(&transfer)
                        && let Some(parent_txid) = fee_wallet::received(&transfer).txid
                        && let Some(state) = self.submitted_by_others(parent_txid)?
                    {
                        return Ok(Some(state));
                    }
                    // e.g. somebody else broadcast it and the nodes dropped it, or a reorg replaced
                    // it: we can't submit it in time any more
                    if fee_wallet::is_accepted(&transfer) && now() > self.quotes[id].submit_by {
                        return Ok(Some(TransferState::Expired));
                    }
                    let expired = self.wallet.expire(&transfer, now())?;
                    return Ok(expired.then_some(TransferState::Expired));
                };
                // somebody else may have paid for it with a child of their own
                if let Some(state) = self.submitted_by_others(parent.compute_txid())? {
                    return Ok(Some(state));
                }
                // past the broadcast deadline the others may have failed the transfer
                if now() > self.quotes[id].submit_by {
                    return Ok(Some(TransferState::Expired));
                }
                // a parent in the mempool without a child, e.g. back from a reorg, spends its
                // inputs there: they are only missing from the chain
                let parent_txid = parent.compute_txid();
                let in_mempool = self.bitcoind_rpc.tx_confirmations(&parent_txid)? == Some(0);
                let inputs = parent
                    .input
                    .iter()
                    .map(|i| match in_mempool {
                        true => self.bitcoind_rpc.get_tx_out_in_chain(&i.previous_output),
                        false => self.bitcoind_rpc.get_tx_out(&i.previous_output),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let received = fee_wallet::received(&transfer);
                match check_parent(
                    &parent,
                    quote.fee_amount,
                    quote.max_vsize,
                    &received,
                    &inputs,
                ) {
                    Ok(()) => {}
                    // may still confirm: check again at the next pass
                    Err(Reject::InputUnconfirmed(_)) => return Ok(None),
                    // unless it is gone for good, somebody else may have just broadcast the parent,
                    // which spends it
                    Err(Reject::InputMissing(_)) => {
                        let spent = self.bitcoind_rpc.double_spent_input(&parent)?;
                        return Ok(spent.map(double_spent));
                    }
                    Err(reject) => return Ok(Some(TransferState::Unpaid(reject.to_string()))),
                }
                self.fund_and_submit(id, &parent).map(Some)
            }
            TransferState::Submitted { parent_txid, .. } => self.follow(id, parent_txid),
            // if the nodes drop it, we take over as if nobody had submitted it
            TransferState::SubmittedByOthers { parent_txid } => Ok(Some(
                self.submitted_by_others(parent_txid)?
                    .unwrap_or(TransferState::Quoted),
            )),
            TransferState::Confirmed {
                parent_txid,
                child_txid,
            } => {
                if let Some(state) = self.reorged(id, parent_txid, child_txid)? {
                    return Ok(Some(state));
                }
                let transfer = self.transfer(&self.quotes[id])?;
                if transfer.as_ref().is_some_and(fee_wallet::is_failed) {
                    // it confirmed too late, and can't settle any more. Our child, if it was ours,
                    // spent its coin
                    if let Some(package) = self.quotes[id].package.clone() {
                        self.update(id, |e| e.package = None)?;
                        self.pool.spent(&package.coin);
                    }
                    return Ok(Some(TransferState::Failed));
                }
                let Some(settled) = transfer.filter(fee_wallet::is_settled) else {
                    return Ok(None);
                };
                let coin = self.quotes[id].package.as_ref().map(|p| p.coin);
                self.update(id, |e| {
                    e.package = None;
                    e.received_amount = Some(fee_wallet::received(&settled).amount);
                    e.set_state(TransferState::Settled {
                        parent_txid,
                        child_txid,
                    });
                })?;
                // spent by our child, which is now settled
                if let Some(coin) = coin {
                    self.pool.spent(&coin);
                }
                Ok(None)
            }
            TransferState::Expired => self.watch_expired(id).map(|()| None),
            TransferState::Failed | TransferState::Unpaid(_) | TransferState::Settled { .. } => {
                Ok(None)
            }
        }
    }

    /// Get back the coin of a package that expired, though an old copy of it may still confirm:
    /// free it once none can, or send it back to the pool ourselves, so that none can.
    fn watch_expired(&mut self, id: &str) -> Result<(), Error> {
        let entry = &self.quotes[id];
        let Some(package) = entry.package.clone() else {
            return Ok(());
        };
        let coin = package.coin;
        let reclaim_at = entry.submit_by.saturating_add(RECLAIM_DELAY_SECS);
        // the coin and the parent first: once they are spent or confirmed, so has our child if it
        // did it
        let spent = self.bitcoind_rpc.is_spent_in_chain(&coin.outpoint)?;
        let parent_txid = package.parent.compute_txid();
        let parent = self.bitcoind_rpc.tx_confirmations(&parent_txid)?;
        let ours = self.live_child(&package)?;
        // by our child, or by the TX that sends it back
        if spent {
            let paid_sats = ours.and_then(|(txid, _)| package.fee_sats(&txid));
            self.update(id, |e| {
                e.package = None;
                e.paid_sats = paid_sats;
            })?;
            self.pool.spent(&coin);
            return Ok(());
        }
        // it may still get the transfer through
        if ours.is_some() {
            return Ok(());
        }
        // already on its way back to the pool? Then it isn't free before that confirms
        let unspent = self.bitcoind_rpc.get_tx_out(&coin.outpoint)?.is_some();
        // somebody else's child paid for the parent, or its inputs went elsewhere
        if unspent
            && (parent.is_some_and(|c| c > 0)
                || self
                    .bitcoind_rpc
                    .double_spent_input(&package.parent)?
                    .is_some())
        {
            self.update(id, |e| e.package = None)?;
            self.pool.release(&coin);
            return Ok(());
        }
        if now() <= reclaim_at {
            return Ok(());
        }
        let fee_rate = self.pricing.fee_rate.min(self.pricing.max_fee_rate);
        let fee = Amount::from_sat(fee_rate.saturating_mul(RECLAIM_VSIZE));
        let Ok(tx) = build_reclaim(&coin, &self.pool, fee) else {
            // not worth it until fees drop
            return Ok(());
        };
        // not saved: the coin stays reserved with its package, and the next pass, also after a
        // restart, makes the same TX again
        let sent = self.bitcoind_rpc.send_raw_transaction(&tx);
        if unspent {
            log::info!("reclaiming the coin of expired quote {id}");
            return sent;
        }
        // to raise the fee. The node refuses it if the last one pays as much
        if let Err(e) = sent {
            log::debug!("raising the fee to reclaim the coin of quote {id}: {e}");
        }
        Ok(())
    }

    /// Find out what became of a package whose submission failed: submitted if the node has its
    /// child, otherwise its coin is free again.
    fn resolve_package(&mut self, id: &str) -> Result<Option<TransferState>, Error> {
        let Some(package) = &self.quotes[id].package else {
            return Ok(None);
        };
        if let Some((child_txid, _)) = self.live_child(package)? {
            return Ok(Some(TransferState::Submitted {
                parent_txid: package.parent.compute_txid(),
                child_txid,
            }));
        }
        let coin = package.coin;
        self.update(id, |e| e.package = None)?;
        self.pool.release(&coin);
        Ok(None)
    }

    /// The child the node has, with its confirmations. At most one, since they replace each other.
    fn live_child(&self, package: &Package) -> Result<Option<(Txid, u64)>, Error> {
        for child in package.children.iter().rev() {
            let txid = child.tx.compute_txid();
            if let Some(confirmations) = self.bitcoind_rpc.tx_confirmations(&txid)? {
                return Ok(Some((txid, confirmations)));
            }
        }
        Ok(None)
    }

    /// Follow a submitted package until it confirms: raise its fee if the market's went up, and
    /// submit it again if the node dropped it.
    fn follow(&mut self, id: &str, parent_txid: Txid) -> Result<Option<TransferState>, Error> {
        let entry = &self.quotes[id];
        let package = entry.package.as_ref().expect("submitted");
        let last = package.children.last().expect("submitted");
        // the parent first: once it has confirmed, so has the child that paid for it
        let parent = self.bitcoind_rpc.tx_confirmations(&parent_txid)?;
        let live = self.live_child(package)?;
        if parent.is_some_and(|c| c > 0) {
            let child_txid = live.map(|(txid, _)| txid);
            let fee_rate = child_txid.and_then(|txid| package.fee_rate(&txid));
            let paid_sats = child_txid.and_then(|txid| package.fee_sats(&txid));
            let coin = package.coin;
            // ours stays until the transfer settles, in case a reorg takes the parent out again
            let ours = child_txid.is_some();
            self.update(id, |e| {
                if !ours {
                    e.package = None;
                }
                e.fee_rate = fee_rate;
                e.paid_sats = paid_sats;
                e.set_state(TransferState::Confirmed {
                    parent_txid,
                    child_txid,
                });
            })?;
            if !ours {
                // somebody else's child paid, so ours can't confirm any more
                self.pool.release(&coin);
            }
            return Ok(None);
        }
        if parent.is_none() {
            if let Some(input) = self.bitcoind_rpc.double_spent_input(&package.parent)? {
                let coin = package.coin;
                self.update(id, |e| {
                    e.package = None;
                    e.set_state(double_spent(input));
                })?;
                self.pool.release(&coin);
                return Ok(None);
            }
            // too late to submit it again: the others may have failed the transfer. Its coin stays
            // reserved, since an old copy of the package may still confirm (see `watch_expired`)
            if now() > entry.submit_by {
                self.update(id, |e| {
                    e.progress = Progress::Dropped;
                    e.set_state(TransferState::Expired);
                })?;
                return Ok(None);
            }
        }
        let submitted = |child_txid| {
            Some(TransferState::Submitted {
                parent_txid,
                child_txid,
            })
        };
        let max_fee_rate = package.max_fee_rate(entry.quote.topup.as_ref());
        let fee_rate = self.pricing.fee_rate.min(max_fee_rate);
        // past the deadline the parent may confirm too late, and once our wallet has given up on the
        // transfer, we would pay more for nothing
        let too_late = now() > entry.submit_by;
        if fee_rate > last.fee_rate && !too_late && !self.has_failed(id)? {
            return self.submit_child(id, fee_rate).map(submitted);
        }
        let last_txid = last.tx.compute_txid();
        match (parent, live) {
            // the last raise may not have reached the node
            (_, Some((txid, _))) if txid == last_txid => Ok(submitted(txid)),
            // we submit nothing past the deadline
            _ if too_late => Ok(None),
            // paid for by somebody else's child, if it has one: after a reorg it may have none
            (Some(_), None) if self.bitcoind_rpc.has_child_in_mempool(&parent_txid)? => Ok(None),
            _ => {
                self.bitcoind_rpc
                    .submit_package(&package.parent, &last.tx)?;
                Ok(submitted(last_txid))
            }
        }
    }

    /// Where a parent stands that somebody else may have submitted, before we did. `None` if no
    /// node knows it.
    fn submitted_by_others(&self, parent_txid: Txid) -> Result<Option<TransferState>, Error> {
        Ok(match self.bitcoind_rpc.tx_confirmations(&parent_txid)? {
            None => None,
            // a parent without a child, e.g. back from a reorg, waits for ours
            Some(0) if !self.bitcoind_rpc.has_child_in_mempool(&parent_txid)? => None,
            Some(0) => Some(TransferState::SubmittedByOthers { parent_txid }),
            Some(_) => Some(TransferState::Confirmed {
                parent_txid,
                child_txid: None,
            }),
        })
    }

    /// Where a confirmed transfer goes if a reorg took its parent out of the chain: back to
    /// `submitted` if the parent is in the mempool again or our package can be submitted again,
    /// to `unpaid` if a TX that spends one of its inputs confirmed instead, and otherwise back to
    /// waiting for the parent, as if it had just been released, or `expired` once that is too late.
    /// `None` while it is still confirmed.
    fn reorged(
        &mut self,
        id: &str,
        parent_txid: Txid,
        child_txid: Option<Txid>,
    ) -> Result<Option<TransferState>, Error> {
        let package = self.quotes[id].package.clone();
        match self.bitcoind_rpc.tx_confirmations(&parent_txid)? {
            Some(1..) => Ok(None),
            Some(0) => Ok(Some(match (child_txid, &package) {
                // we follow it again, and raise the fee if needed
                (Some(child_txid), Some(_)) => TransferState::Submitted {
                    parent_txid,
                    child_txid,
                },
                _ => TransferState::SubmittedByOthers { parent_txid },
            })),
            None => {
                let parent = match &package {
                    Some(package) => Some(package.parent.clone()),
                    None => self.wallet.released_parent(id)?,
                };
                let spent = match &parent {
                    Some(parent) => self.bitcoind_rpc.double_spent_input(parent)?,
                    None => None,
                };
                // too late to submit it again: the others may have failed the transfer, as when nodes
                // drop a package (see `follow`)
                // Our child's coin stays reserved: an old copy of the package may still confirm (see
                // `watch_expired`).
                if spent.is_none() && now() > self.quotes[id].submit_by {
                    self.update(id, |e| {
                        e.progress = Progress::Dropped;
                        e.set_state(TransferState::Expired);
                    })?;
                    return Ok(Some(TransferState::Expired));
                }
                match (spent, package) {
                    (Some(input), Some(package)) => {
                        // our child can't confirm any more
                        self.update(id, |e| e.package = None)?;
                        self.pool.release(&package.coin);
                        Ok(Some(double_spent(input)))
                    }
                    (Some(input), None) => Ok(Some(double_spent(input))),
                    // we submit ours again, and keep its coin: an old copy may still confirm
                    (None, Some(package)) => Ok(Some(TransferState::Submitted {
                        parent_txid,
                        child_txid: package.children.last().expect("funded").tx.compute_txid(),
                    })),
                    (None, None) => Ok(Some(TransferState::Quoted)),
                }
            }
        }
    }

    /// Whether our wallet has failed the transfer.
    fn has_failed(&self, id: &str) -> Result<bool, Error> {
        let transfer = self.transfer(&self.quotes[id])?;
        Ok(transfer.is_some_and(|t| fee_wallet::is_failed(&t)))
    }

    /// What a coin must be worth to pay for a parent of `parent_vsize` and `topup`, and leave some
    /// change.
    fn coin_value(&self, parent_vsize: u64, topup: Option<&Topup>) -> Amount {
        coin_value(self.pricing.fee_rate, parent_vsize, topup)
    }

    fn topup_fee(&self) -> Amount {
        topup_fee(&self.pricing)
    }

    fn fund_and_submit(&mut self, id: &str, parent: &Transaction) -> Result<TransferState, Error> {
        let vsize = parent.vsize() as u64;
        let topup = self.quotes[id].quote.topup.clone();
        let pricing = self.pricing;
        let quoted = self.quotes[id].quoted_fee_rate;
        let (min, wanted) = release_coin(&pricing, quoted, vsize, topup.as_ref());
        let coin = self.pool.take(&self.bitcoind_rpc, min, wanted)?;
        let package = Package {
            parent: parent.clone(),
            coin,
            children: vec![],
        };
        if let Err(e) = self.update(id, |entry| entry.package = Some(package)) {
            self.pool.release(&coin);
            return Err(e);
        }
        let package = self.quotes[id].package.as_ref().expect("funded");
        let fee_rate = pricing.fee_rate.min(package.max_fee_rate(topup.as_ref()));
        // on an error, the next pass finds out whether the node took the package
        match self.submit_child(id, fee_rate) {
            Ok(child_txid) => Ok(TransferState::Submitted {
                parent_txid: parent.compute_txid(),
                child_txid,
            }),
            // the sender's signature or witness is invalid: it pays no fee and never will
            Err(Error::Refused(reply)) if BitcoindRpc::script_fails(&reply, parent) => {
                let state = self.resolve_package(id)?;
                Ok(state.unwrap_or(TransferState::Unpaid(
                    "the parent's scripts fail".to_string(),
                )))
            }
            // until the next pass, others can use the coin
            Err(e @ Error::Refused(_)) => self.resolve_package(id)?.ok_or(e),
            Err(e) => Err(e),
        }
    }

    /// Submit the package of `id` with a new child paying `fee_rate`, which replaces the last one.
    fn submit_child(&mut self, id: &str, fee_rate: u64) -> Result<Txid, Error> {
        let entry = &self.quotes[id];
        // unless it was sent on its own already, e.g. before a reorg
        let topup = entry
            .quote
            .topup
            .as_ref()
            .filter(|_| entry.topup_sent.is_none());
        let topup = topup.map(Topup::output);
        let package = entry.package.as_ref().expect("funded");
        let parent = package.parent.clone();
        let fee = package_sats(fee_rate, parent.vsize() as u64, topup.is_some());
        let tx = build_child(
            &parent,
            &package.coin,
            &self.pool,
            Amount::from_sat(fee),
            topup.as_ref(),
        )?;
        let txid = tx.compute_txid();
        let child = Child {
            tx: tx.clone(),
            fee_rate,
        };
        // saved before submitting, in case the reply is lost or we stop
        self.update(id, |e| {
            let package = e.package.as_mut().expect("funded");
            package.children.push(child);
        })?;
        self.bitcoind_rpc.submit_package(&parent, &tx)?;
        Ok(txid)
    }
}

/// Whether we failed the invoice ourselves, before a payment arrived.
fn is_withdrawn(transfer: &Transfer) -> bool {
    fee_wallet::is_failed(transfer) && !fee_wallet::has_payment(transfer)
}

fn double_spent(input: usize) -> TransferState {
    TransferState::Unpaid(Reject::InputMissing(input).to_string())
}

/// What a coin must be worth to pay for a parent of `parent_vsize` and `topup` at `fee_rate`, and
/// leave some change.
/// The fee of a top-up sent on its own: the quote priced it at no more than this.
fn topup_fee(pricing: &Pricing) -> Amount {
    let fee_rate = pricing.fee_rate.min(pricing.max_fee_rate);
    Amount::from_sat(fee_rate.saturating_mul(TOPUP_TX_VSIZE))
}

/// The smallest coin that can send `topup` on its own.
fn topup_coin_value(pricing: &Pricing, topup: &Topup) -> Amount {
    Amount::from_sat(topup.sats) + topup_fee(pricing) + Amount::from_sat(MIN_CHANGE_SATS)
}

/// The smallest coin for the child of a parent of `vsize` quoted at `quoted_fee_rate`, and the
/// coin it should get if possible.
fn release_coin(
    pricing: &Pricing,
    quoted_fee_rate: u64,
    vsize: u64,
    topup: Option<&Topup>,
) -> (Amount, Amount) {
    // with room to raise the fee, if possible. Otherwise a coin of the size counted for the quote
    // (see `enough_coins`), even if the market has risen since: the first child pays what it can
    let wanted = pricing.max_fee_rate.max(pricing.fee_rate);
    let wanted = coin_value(wanted, vsize, topup);
    (coin_value(quoted_fee_rate, vsize, topup), wanted)
}

/// Whether the pool's known coins can fund a new transfer that needs a coin of `needed`, on top of
/// what `entries` may still need at `now`. If not, the coin size it counted.
fn enough_coins<'a>(
    pricing: &Pricing,
    pool: &Pool,
    entries: impl Iterator<Item = &'a Entry> + Clone,
    needed: Amount,
    now: u64,
) -> Result<(), Amount> {
    let (counted, largest) = counted_against_coins(pricing, entries, needed, now);
    if counted >= pool.count_known(largest) {
        return Err(largest);
    }
    Ok(())
}

/// How many transfers count against our coins (see [`enough_coins`]), and the coin the largest of
/// them and `needed` need.
fn counted_against_coins<'a>(
    pricing: &Pricing,
    entries: impl Iterator<Item = &'a Entry> + Clone,
    needed: Amount,
    now: u64,
) -> (usize, Amount) {
    // We reserve no coin before the release, and can't NACK a payment, so each open quote and each
    // transfer we may still fund counts against our coins already: otherwise more could be paid
    // and released than we can fund, and their senders' assets would be locked. Transfers that
    // share an input count twice, since we don't know their inputs yet.
    let waiting: Vec<&Entry> = entries
        .clone()
        // past the deadline we fund none of them
        .filter(|e| {
            e.package.is_none()
                && now <= e.submit_by
                && matches!(
                    e.state,
                    TransferState::Quoted | TransferState::SubmittedByOthers { .. }
                )
        })
        .collect();
    // so is a top-up we still owe for a parent somebody else's child paid
    let owed: Vec<&Topup> = entries
        .filter(|e| owes_topup(e))
        .filter_map(|e| e.quote.topup.as_ref())
        .collect();
    // each counted against coins that can fund the largest of them
    let largest = waiting
        .iter()
        .map(|e| coin_value(e.quoted_fee_rate, e.quote.max_vsize, e.quote.topup.as_ref()))
        .chain(owed.iter().map(|t| topup_coin_value(pricing, t)))
        .fold(needed, Amount::max);
    (waiting.len() + owed.len(), largest)
}

pub fn coin_value(fee_rate: u64, parent_vsize: u64, topup: Option<&Topup>) -> Amount {
    let fee = package_sats(fee_rate, parent_vsize, topup.is_some());
    let topup = topup.map_or(0, |t| t.sats);
    Amount::from_sat(fee.saturating_add(topup).saturating_add(MIN_CHANGE_SATS))
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

/// Whether we owe `entry` a top-up on its own: somebody else's child paid for its parent, without
/// the top-up, and it isn't sent yet.
fn owes_topup(entry: &Entry) -> bool {
    entry.quote.topup.is_some()
        && entry.topup_sent.is_none()
        && matches!(
            entry.state,
            TransferState::Confirmed {
                child_txid: None,
                ..
            } | TransferState::Settled {
                child_txid: None,
                ..
            }
        )
}

#[cfg(test)]
mod tests {
    use rgb_lib::{
        BitcoinNetwork,
        bitcoin::{absolute::LockTime, hashes::Hash, transaction::Version},
    };

    use super::*;
    use crate::pool::{self, Target};

    const PRICING: Pricing = Pricing {
        fee_rate: 2,
        max_fee_rate: 20,
        units_per_sat: (1, 1),
        max_parent_vsize: 1_000,
        max_topup_sats: 10_000,
    };
    const VSIZE: u64 = 300;

    fn topup(sats: u64) -> Option<Topup> {
        Some(Topup {
            sats,
            script_pubkey: ScriptBuf::new(),
        })
    }

    fn entry(state: TransferState, topup: Option<Topup>) -> Entry {
        let script = ScriptBuf::from_hex("0014751e76e8199196d454941c45d1b3a323f1433bd6").unwrap();
        let recipient =
            rgb_lib::no_wallet::recipient_id_from_script_buf(script, BitcoinNetwork::Regtest);
        Entry {
            quote: Quote {
                quote_id: "quote".to_string(),
                asset_id: "asset".to_string(),
                fee_amount: 1,
                invoice: Invoice::new(format!("rgb:~/~/~/{recipient}")).unwrap(),
                max_vsize: VSIZE,
                expires_at: 0,
                topup,
                client_ref: None,
            },
            batch_transfer_idx: 7,
            submit_by: SUBMIT_BY,
            state,
            finished_at: None,
            progress: Progress::Quoted,
            txid: None,
            fee_rate: None,
            quoted_fee_rate: PRICING.fee_rate,
            confirmations: 0,
            received_amount: None,
            paid_sats: None,
            package: None,
            topup_sent: None,
        }
    }

    /// The UNIX time the tests check at: before the deadline of the entries.
    const NOW: u64 = 1_000;
    /// The deadline of the entries.
    const SUBMIT_BY: u64 = 2_000;

    fn parent() -> Txid {
        Txid::all_zeros()
    }

    fn confirmed_by_others() -> TransferState {
        TransferState::Confirmed {
            parent_txid: parent(),
            child_txid: None,
        }
    }

    /// The coin a quote without a top-up needs.
    fn plain() -> Amount {
        coin_value(PRICING.fee_rate, VSIZE, None)
    }

    fn check(coins: &[u64], entries: &[Entry]) -> Result<(), Amount> {
        check_at(coins, entries, NOW)
    }

    fn check_at(coins: &[u64], entries: &[Entry], now: u64) -> Result<(), Amount> {
        let target = Target {
            coins: coins.len(),
            coin_value: plain(),
        };
        let pool = pool::with_known(target, coins);
        enough_coins(&PRICING, &pool, entries.iter(), plain(), now)
    }

    #[test]
    fn each_open_quote_counts_against_a_coin() {
        let coins = [plain().to_sat(); 2];
        assert_eq!(check(&coins, &[]), Ok(()));
        assert_eq!(check(&coins, &[entry(TransferState::Quoted, None)]), Ok(()));
        let quoted = [
            entry(TransferState::Quoted, None),
            entry(TransferState::Quoted, None),
        ];
        assert_eq!(check(&coins, &quoted), Err(plain()));
        // so does a parent somebody else submitted, which we may still fund
        let others = TransferState::SubmittedByOthers {
            parent_txid: parent(),
        };
        let waiting = [entry(TransferState::Quoted, None), entry(others, None)];
        assert_eq!(check(&coins, &waiting), Err(plain()));
    }

    #[test]
    fn ended_transfers_count_against_no_coin() {
        let child = Some(Txid::all_zeros());
        for state in [
            TransferState::Failed,
            TransferState::Expired,
            TransferState::Unpaid("spent elsewhere".to_string()),
            TransferState::Confirmed {
                parent_txid: parent(),
                child_txid: child,
            },
            TransferState::Settled {
                parent_txid: parent(),
                child_txid: child,
            },
            // somebody else paid, and there is no top-up to send
            confirmed_by_others(),
        ] {
            let ended = [entry(state.clone(), None), entry(state.clone(), None)];
            assert_eq!(check(&[plain().to_sat()], &ended), Ok(()), "{state:?}");
        }
    }

    #[test]
    fn coins_are_counted_at_the_size_of_the_largest_quote() {
        let with_topup = coin_value(PRICING.fee_rate, VSIZE, topup(10_000).as_ref());
        let quoted = [entry(TransferState::Quoted, topup(10_000))];
        // neither coin can fund the quote with the top-up
        assert_eq!(check(&[plain().to_sat(); 2], &quoted), Err(with_topup));
        assert_eq!(check(&[with_topup.to_sat(); 2], &quoted), Ok(()));
    }

    #[test]
    fn coins_are_counted_at_the_fee_rate_of_each_quote() {
        // quoted before the market fell
        let mut quoted = entry(TransferState::Quoted, None);
        quoted.quoted_fee_rate = 10;
        let then = coin_value(10, VSIZE, None);
        assert_eq!(check(&[plain().to_sat(); 2], &[quoted]), Err(then));
        // and its child gets a coin of that size
        assert_eq!(release_coin(&PRICING, 10, VSIZE, None).0, then);
    }

    #[test]
    fn a_child_gets_a_coin_of_the_size_counted_after_the_market_rose() {
        let risen = Pricing {
            fee_rate: 10,
            ..PRICING
        };
        let (min, wanted) = release_coin(&risen, PRICING.fee_rate, VSIZE, None);
        assert_eq!(min, plain());
        assert_eq!(wanted, coin_value(PRICING.max_fee_rate, VSIZE, None));
    }

    #[test]
    fn nothing_past_its_deadline_counts_against_a_coin() {
        let others = TransferState::SubmittedByOthers {
            parent_txid: parent(),
        };
        let waiting = [
            entry(TransferState::Quoted, None),
            entry(others.clone(), None),
        ];
        let coins = [plain().to_sat(); 2];
        assert_eq!(check(&coins, &waiting), Err(plain()));
        assert_eq!(check_at(&coins, &waiting, SUBMIT_BY + 1), Ok(()));
    }

    #[test]
    fn an_owed_topup_counts_against_a_coin_until_it_is_sent() {
        let large = 2 * plain().to_sat();
        let settled = TransferState::Settled {
            parent_txid: parent(),
            child_txid: None,
        };
        for state in [confirmed_by_others(), settled] {
            let owed = [entry(state.clone(), topup(1_000))];
            assert!(check(&[large], &owed).is_err(), "{state:?}");
            let mut sent = entry(state.clone(), topup(1_000));
            let tx = Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![],
                output: vec![],
            };
            sent.topup_sent = Some((tx, None));
            assert_eq!(check(&[large], &[sent]), Ok(()), "{state:?}");
        }
    }

    #[test]
    fn a_coin_too_small_for_an_owed_topup_is_not_counted() {
        let topup_coin = topup_coin_value(&PRICING, topup(10_000).as_ref().unwrap());
        assert!(topup_coin > plain());
        let owed = [entry(confirmed_by_others(), topup(10_000))];
        assert_eq!(check(&[plain().to_sat(); 3], &owed), Err(topup_coin));
        assert_eq!(check(&[topup_coin.to_sat(); 3], &owed), Ok(()));
    }

    #[test]
    fn every_state_is_kept_in_the_store() {
        let (parent_txid, child_txid) = (parent(), Txid::from_byte_array([1; 32]));
        let states = [
            TransferState::Quoted,
            TransferState::Failed,
            TransferState::Expired,
            TransferState::Unpaid("underpaid".to_string()),
            TransferState::Submitted {
                parent_txid,
                child_txid,
            },
            TransferState::SubmittedByOthers { parent_txid },
            confirmed_by_others(),
            TransferState::Settled {
                parent_txid,
                child_txid: Some(child_txid),
            },
        ];
        // once accepted, the API shows a failed transfer as expired
        for progress in [Progress::Quoted, Progress::Acked] {
            for state in &states {
                let mut store = Store::in_memory().unwrap();
                let mut saved = entry(TransferState::Quoted, None);
                saved.progress = progress;
                saved.set_state(state.clone());
                store.save(&saved).unwrap();
                let loaded = store.load().unwrap().remove(0);
                assert_eq!(loaded.state, *state);
                assert_eq!(loaded.progress, saved.progress);
                assert_eq!(loaded.batch_transfer_idx, saved.batch_transfer_idx);
            }
        }
    }
}
