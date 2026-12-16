//! The core loop: quote, wait for the released parent, check it, fund and submit the package,
//! follow it until the transfer settles.

use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use rgb_lib::{
    TransferStatus,
    bitcoin::{Amount, Transaction, Txid},
    wallet::Invoice,
};

use crate::{
    Error,
    child::build_child,
    fee_wallet::{self, FeeWallet},
    pool::{Coin, Pool},
    pricing::{CHILD_VSIZE, Pricing, package_sats},
    rpc::BitcoindRpc,
    validator::{Reject, check_parent},
};

/// How long after a quote the Fee Sponsor may still submit its package. rgb-lib only accepts a
/// payment if the sender's proxy keeps the signed parent for at least 24 hours, so the broadcast
/// deadline is always later than that. The hour less leaves time to confirm.
pub const SUBMIT_WINDOW_SECS: u64 = 23 * 3600;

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
            Self::Quoted | Self::Submitted { .. } | Self::Confirmed { .. } => false,
            Self::Failed | Self::Expired | Self::Unpaid(_) | Self::Settled { .. } => true,
        }
    }
}

/// How far a payment is while its transfer is `Quoted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// no payment yet
    Quoted,
    /// the consignment has recent history: rgb-lib accepts it once that has enough confirmations
    Received,
    /// we accepted the payment, and wait for the other recipients
    Acked,
    /// we have the parent
    Released,
}

/// Where a transfer is, as the API reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// a state of the protocol
    pub state: &'static str,
    /// the parent
    pub txid: Option<Txid>,
    /// our child, if it is the one that pays
    pub child_txid: Option<Txid>,
    /// what our child pays, in sat/vB
    pub fee_rate: Option<u64>,
    /// confirmations of the parent, once submitted. No longer counted once settled
    pub confirmations: Option<u64>,
    /// why the Fee Sponsor didn't pay
    pub reason: Option<String>,
}

struct Entry {
    quote: Quote,
    /// UNIX timestamp in seconds. Never submit later
    submit_by: u64,
    state: TransferState,
    /// UNIX timestamp in seconds, once the state is final
    finished_at: Option<u64>,
    progress: Progress,
    /// the parent, once we know of it
    txid: Option<Txid>,
    /// sat/vB the confirmed child paid
    fee_rate: Option<u64>,
    /// confirmations of the parent
    confirmations: u64,
    /// the package sent to the node, which may or may not have accepted it, e.g. if its reply was
    /// lost
    package: Option<Package>,
}

impl Entry {
    fn report(&self) -> Report {
        let mut report = Report {
            state: "",
            txid: self.txid,
            child_txid: None,
            fee_rate: None,
            confirmations: None,
            reason: None,
        };
        report.state = match &self.state {
            TransferState::Quoted => match self.progress {
                Progress::Quoted => "quoted",
                Progress::Received => "received",
                Progress::Acked => "acked",
                Progress::Released => "released",
            },
            // once we have accepted the payment, only the others or the deadline can fail it
            TransferState::Failed => match self.progress {
                Progress::Quoted | Progress::Received => {
                    report.reason = Some("too low, of another asset or invalid".to_string());
                    "nacked"
                }
                Progress::Acked | Progress::Released => "expired",
            },
            TransferState::Expired => "expired",
            TransferState::Unpaid(reason) => {
                report.reason = Some(reason.clone());
                "unpaid"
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

struct Package {
    parent: Transaction,
    /// stays reserved, so that no other child spends it meanwhile
    coin: Coin,
    /// each pays a higher fee than the one before and replaces it
    children: Vec<Child>,
}

impl Package {
    /// What its child `txid` pays, in sat/vB.
    fn fee_rate(&self, txid: &Txid) -> Option<u64> {
        let child = self.children.iter().find(|c| c.tx.compute_txid() == *txid);
        child.map(|c| c.fee_rate)
    }

    /// The highest fee rate the coin can pay, in sat/vB.
    fn max_fee_rate(&self) -> u64 {
        let sats = self.coin.value.to_sat().saturating_sub(MIN_CHANGE_SATS);
        sats / (self.parent.vsize() as u64 + CHILD_VSIZE)
    }
}

struct Child {
    tx: Transaction,
    /// sat/vB it pays for the package
    fee_rate: u64,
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
    /// every quote issued and where its transfer is, by quote ID. In memory only for now
    quotes: HashMap<String, Entry>,
}

impl Sponsor {
    pub fn new(
        pricing: Pricing,
        quote_ttl_secs: u64,
        submit_window_secs: u64,
        wallet: FeeWallet,
        pool: Pool,
        bitcoind_rpc: BitcoindRpc,
    ) -> Self {
        Self {
            pricing,
            quote_ttl_secs,
            submit_window_secs,
            wallet,
            pool,
            bitcoind_rpc,
            quotes: HashMap::new(),
        }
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
        self.pool
            .refill(&self.bitcoind_rpc, self.pricing.paid_fee_rate())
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
    pub fn check_ready(&mut self, parent_vsize: u64) -> Result<(), Error> {
        self.pricing.check_fee_rate()?;
        let coin_value = self.coin_value(parent_vsize);
        if !self.pool.has_known_coin(&self.bitcoind_rpc, coin_value)? {
            return Err(Error::NoFunds(coin_value.to_sat()));
        }
        Ok(())
    }

    /// Take back a quote that its sender never got.
    pub fn withdraw(&mut self, quote: &Quote) -> Result<(), Error> {
        if let Some(transfer) = self.wallet.transfer(&quote.asset_id, &quote.quote_id)? {
            self.wallet.withdraw(&transfer)?;
        }
        self.quotes.remove(&quote.quote_id);
        Ok(())
    }

    /// Forget the transfers that reached a final state at least `keep_secs` ago.
    pub fn forget_finished(&mut self, keep_secs: u64) {
        let now = now();
        self.quotes.retain(|_, e| {
            e.finished_at
                .is_none_or(|at| now < at.saturating_add(keep_secs))
        });
    }

    pub fn pricing(&self) -> &Pricing {
        &self.pricing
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
        self.check_request(asset_id, parent_vsize)?;
        self.pricing.check_fee_rate()?;
        let coin_value = self.coin_value(parent_vsize);
        if !self.pool.has_coin(&self.bitcoind_rpc, coin_value)? {
            return Err(Error::NoFunds(coin_value.to_sat()));
        }
        let fee_amount = self.pricing.asset_fee(parent_vsize);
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
        };
        self.quotes.insert(
            quote.quote_id.clone(),
            Entry {
                quote: quote.clone(),
                submit_by: quoted_at + self.submit_window_secs,
                state: TransferState::Quoted,
                finished_at: None,
                progress: Progress::Quoted,
                txid: None,
                fee_rate: None,
                confirmations: 0,
                package: None,
            },
        );
        Ok(quote)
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
            let advanced = self.advance(&id).map(|state| {
                if let Some(state) = state {
                    let entry = self.quotes.get_mut(&id).expect("listed");
                    entry.finished_at = state.is_final().then(now);
                    entry.state = state;
                }
            });
            let counted = self.count_confirmations(&id);
            if let Err(e) = advanced.and(counted) {
                errors.insert(id, e);
            }
        }
        Ok(errors)
    }

    /// Look up the confirmations of a parent that confirmed but hasn't settled.
    fn count_confirmations(&mut self, id: &str) -> Result<(), Error> {
        if let TransferState::Confirmed { parent_txid, .. } = self.quotes[id].state {
            let confirmations = self.bitcoind_rpc.tx_confirmations(&parent_txid)?;
            self.quotes.get_mut(id).expect("listed").confirmations = confirmations.unwrap_or(0);
        }
        Ok(())
    }

    fn advance(&mut self, id: &str) -> Result<Option<TransferState>, Error> {
        let entry = &self.quotes[id];
        let quote = entry.quote.clone();
        match entry.state.clone() {
            TransferState::Quoted => {
                if let Some(submitted) = self.resolve_package(id)? {
                    return Ok(Some(submitted));
                }
                let Some(transfer) = self.wallet.transfer(&quote.asset_id, id)? else {
                    return Ok(None);
                };
                let entry = self.quotes.get_mut(id).expect("listed");
                entry.txid = fee_wallet::received(&transfer).txid.or(entry.txid);
                entry.progress = match transfer.status {
                    TransferStatus::WaitingSafeHeight => Progress::Received,
                    TransferStatus::WaitingBroadcast => Progress::Acked,
                    TransferStatus::WaitingConfirmations => Progress::Released,
                    _ => entry.progress,
                };
                if fee_wallet::is_failed(&transfer) {
                    return Ok(Some(TransferState::Failed));
                }
                let Some(parent) = self.wallet.released_parent(id)? else {
                    // somebody else may have broadcast it before it was released to us
                    if fee_wallet::is_accepted(&transfer)
                        && let Some(parent_txid) = fee_wallet::received(&transfer).txid
                        && let Some(1..) = self.bitcoind_rpc.tx_confirmations(&parent_txid)?
                    {
                        return Ok(Some(TransferState::Confirmed {
                            parent_txid,
                            child_txid: None,
                        }));
                    }
                    let expired = self.wallet.expire(&transfer, now())?;
                    return Ok(expired.then_some(TransferState::Expired));
                };
                // somebody else may have paid for it with a child of their own: we get our fee all
                // the same once it confirms
                let parent_txid = parent.compute_txid();
                match self.bitcoind_rpc.tx_confirmations(&parent_txid)? {
                    None => {}
                    Some(0) => return Ok(None),
                    Some(_) => {
                        return Ok(Some(TransferState::Confirmed {
                            parent_txid,
                            child_txid: None,
                        }));
                    }
                }
                // past the broadcast deadline the others may have failed the transfer
                if now() > self.quotes[id].submit_by {
                    return Ok(Some(TransferState::Expired));
                }
                let inputs = parent
                    .input
                    .iter()
                    .map(|i| self.bitcoind_rpc.get_tx_out(&i.previous_output))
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
            TransferState::Confirmed {
                parent_txid,
                child_txid,
            } => {
                let settled = self
                    .wallet
                    .transfer(&quote.asset_id, id)?
                    .is_some_and(|t| fee_wallet::is_settled(&t));
                Ok(settled.then_some(TransferState::Settled {
                    parent_txid,
                    child_txid,
                }))
            }
            TransferState::Failed
            | TransferState::Expired
            | TransferState::Unpaid(_)
            | TransferState::Settled { .. } => Ok(None),
        }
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
        self.pool.release(&coin);
        self.quotes.get_mut(id).expect("listed").package = None;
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
            let coin = package.coin;
            if child_txid.is_none() {
                // somebody else's child paid, so ours can't confirm any more
                self.pool.release(&coin);
            }
            let entry = self.quotes.get_mut(id).expect("listed");
            entry.package = None;
            entry.fee_rate = fee_rate;
            return Ok(Some(TransferState::Confirmed {
                parent_txid,
                child_txid,
            }));
        }
        if parent.is_none() {
            if let Some(input) = self.bitcoind_rpc.double_spent_input(&package.parent)? {
                let coin = package.coin;
                self.pool.release(&coin);
                self.quotes.get_mut(id).expect("listed").package = None;
                return Ok(Some(double_spent(input)));
            }
            // too late to submit it again
            if now() > entry.submit_by {
                return Ok(None);
            }
        }
        let submitted = |child_txid| {
            Some(TransferState::Submitted {
                parent_txid,
                child_txid,
            })
        };
        let fee_rate = self.pricing.paid_fee_rate().min(package.max_fee_rate());
        // once our wallet has given up on the transfer, we would pay more for nothing
        if fee_rate > last.fee_rate && !self.has_failed(id)? {
            return self.submit_child(id, fee_rate).map(submitted);
        }
        let last_txid = last.tx.compute_txid();
        match (parent, live) {
            // the last raise may not have reached the node
            (_, Some((txid, _))) if txid == last_txid => Ok(submitted(txid)),
            // paid for by somebody else's child
            (Some(_), None) => Ok(None),
            _ => {
                self.bitcoind_rpc
                    .submit_package(&package.parent, &last.tx)?;
                Ok(submitted(last_txid))
            }
        }
    }

    /// Whether our wallet has failed the transfer.
    fn has_failed(&self, id: &str) -> Result<bool, Error> {
        let transfer = self.wallet.transfer(&self.quotes[id].quote.asset_id, id)?;
        Ok(transfer.is_some_and(|t| fee_wallet::is_failed(&t)))
    }

    /// What a coin must be worth to pay for a parent of `parent_vsize` and leave some change.
    fn coin_value(&self, parent_vsize: u64) -> Amount {
        coin_value(self.pricing.paid_fee_rate(), parent_vsize)
    }

    fn fund_and_submit(&mut self, id: &str, parent: &Transaction) -> Result<TransferState, Error> {
        let vsize = parent.vsize() as u64;
        // with room to raise the fee, if possible
        let wanted = coin_value(self.pricing.max_fee_rate, vsize);
        let coin = self
            .pool
            .take(&self.bitcoind_rpc, self.coin_value(vsize), wanted)?;
        self.quotes.get_mut(id).expect("listed").package = Some(Package {
            parent: parent.clone(),
            coin,
            children: vec![],
        });
        // on an error, the next pass finds out whether the node took the package
        match self.submit_child(id, self.pricing.paid_fee_rate()) {
            Ok(child_txid) => Ok(TransferState::Submitted {
                parent_txid: parent.compute_txid(),
                child_txid,
            }),
            // e.g. because of an invalid signature: until the next pass, others can use the coin
            Err(e @ Error::Refused(_)) => self.resolve_package(id)?.ok_or(e),
            Err(e) => Err(e),
        }
    }

    /// Submit the package of `id` with a new child paying `fee_rate`, which replaces the last one.
    fn submit_child(&mut self, id: &str, fee_rate: u64) -> Result<Txid, Error> {
        let entry = self.quotes.get_mut(id).expect("listed");
        let package = entry.package.as_mut().expect("funded");
        let fee = package_sats(fee_rate, package.parent.vsize() as u64);
        let tx = build_child(
            &package.parent,
            &package.coin,
            &self.pool,
            Amount::from_sat(fee),
        )?;
        let txid = tx.compute_txid();
        // remembered before submitting, in case the reply is lost
        package.children.push(Child {
            tx: tx.clone(),
            fee_rate,
        });
        self.bitcoind_rpc.submit_package(&package.parent, &tx)?;
        Ok(txid)
    }
}

fn double_spent(input: usize) -> TransferState {
    TransferState::Unpaid(Reject::InputMissing(input).to_string())
}

fn coin_value(fee_rate: u64, parent_vsize: u64) -> Amount {
    Amount::from_sat(package_sats(fee_rate, parent_vsize).saturating_add(MIN_CHANGE_SATS))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}
