//! The core loop: quote, wait for the released parent, check it, fund and submit the package,
//! follow it until the transfer settles.

use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use rgb_lib::{
    bitcoin::{Amount, Transaction, Txid},
    wallet::Invoice,
};

use crate::{
    Error,
    child::build_child,
    fee_wallet::{self, FeeWallet},
    pool::{Coin, Pool},
    pricing::Pricing,
    rpc::BitcoindRpc,
    validator::{Reject, check_parent},
};

/// How long after a quote the Fee Sponsor may still submit its package. rgb-lib only accepts a
/// payment if the sender's proxy keeps the signed parent for at least 24 hours, so the broadcast
/// deadline is always later than that. The hour less leaves time to confirm.
pub const SUBMIT_WINDOW_SECS: u64 = 23 * 3600;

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

/// Where a sponsored transfer is. PoC subset of the design's states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    /// waiting for the payment and the released parent
    Quoted,
    /// rgb-lib failed the transfer: we refused the payment (e.g. underpaid, wrong asset, invalid
    /// consignment), or another recipient didn't accept theirs in time
    Failed,
    /// nobody paid before the quote expired, or we couldn't submit the parent in time
    Expired,
    /// the released parent failed a check: not paid for
    Unpaid(String),
    Submitted {
        parent_txid: Txid,
        child_txid: Txid,
    },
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

struct Entry {
    quote: Quote,
    /// UNIX timestamp in seconds. Never submit later
    submit_by: u64,
    state: TransferState,
    /// the package last sent to the node, until we know whether the node has it
    pending: Option<Pending>,
}

/// A package the node may or may not have accepted, e.g. if its reply was lost.
struct Pending {
    parent_txid: Txid,
    child_txid: Txid,
    /// stays reserved, so that no other child spends it meanwhile
    coin: Coin,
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

    /// Split a large coin of the pool if it runs out of coins, to be called now and then: it reads
    /// the node's whole UTXO set.
    pub fn refill_pool(&mut self) -> Result<Option<Txid>, Error> {
        self.pool.refill(&self.bitcoind_rpc, self.pricing.fee_rate)
    }

    /// Quote the fee for a parent of `parent_vsize`. The sender's wallet gets the size by building
    /// the send without signing, saving or reserving anything (`send_begin` with `dry_run`).
    ///
    /// Fails if the pool has no coin free that could pay for it now. The coin isn't reserved, or
    /// quotes that nobody pays would use up the pool.
    pub fn quote(&mut self, asset_id: &str, parent_vsize: u64) -> Result<Quote, Error> {
        self.pricing.check_parent_vsize(parent_vsize)?;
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
                pending: None,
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

    /// One pass of the loop over every open transfer, to be called repeatedly.
    ///
    /// Returns the quotes that failed to refresh or advance and why: they don't hold up the others, and are
    /// tried again at the next pass.
    pub fn tick(&mut self) -> Result<HashMap<String, Error>, Error> {
        let mut errors = self.wallet.refresh()?;
        let ids: Vec<String> = self.quotes.keys().cloned().collect();
        for id in ids {
            match self.advance(&id) {
                Ok(Some(state)) => self.quotes.get_mut(&id).expect("listed").state = state,
                Ok(None) => {}
                Err(e) => {
                    errors.insert(id, e);
                }
            }
        }
        Ok(errors)
    }

    fn advance(&mut self, id: &str) -> Result<Option<TransferState>, Error> {
        let entry = &self.quotes[id];
        let quote = entry.quote.clone();
        match entry.state.clone() {
            TransferState::Quoted => {
                if let Some(submitted) = self.resolve_pending(id)? {
                    return Ok(Some(submitted));
                }
                let Some(transfer) = self.wallet.transfer(&quote.asset_id, id)? else {
                    return Ok(None);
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
            TransferState::Submitted {
                parent_txid,
                child_txid,
            } => match self.bitcoind_rpc.tx_confirmations(&parent_txid)? {
                Some(c) if c > 0 => {
                    let ours = self.bitcoind_rpc.tx_confirmations(&child_txid)?;
                    Ok(Some(TransferState::Confirmed {
                        parent_txid,
                        child_txid: ours.map(|_| child_txid),
                    }))
                }
                _ => Ok(None),
            },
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
    fn resolve_pending(&mut self, id: &str) -> Result<Option<TransferState>, Error> {
        let entry = self.quotes.get_mut(id).expect("listed");
        let Some(pending) = &entry.pending else {
            return Ok(None);
        };
        let known = self.bitcoind_rpc.tx_confirmations(&pending.child_txid)?;
        let submitted = known.map(|_| TransferState::Submitted {
            parent_txid: pending.parent_txid,
            child_txid: pending.child_txid,
        });
        if submitted.is_none() {
            self.pool.release(&pending.coin);
        }
        entry.pending = None;
        Ok(submitted)
    }

    /// What a coin must be worth to pay for a parent of `parent_vsize` and leave some change.
    fn coin_value(&self, parent_vsize: u64) -> Amount {
        Amount::from_sat(
            self.pricing
                .package_sats(parent_vsize)
                .saturating_add(1_000),
        )
    }

    fn fund_and_submit(&mut self, id: &str, parent: &Transaction) -> Result<TransferState, Error> {
        let fee = Amount::from_sat(self.pricing.package_sats(parent.vsize() as u64));
        let coin_value = self.coin_value(parent.vsize() as u64);
        let coin = self.pool.take(&self.bitcoind_rpc, coin_value)?;
        let child = match build_child(parent, &coin, &self.pool, fee) {
            Ok(child) => child,
            Err(e) => {
                self.pool.release(&coin);
                return Err(e);
            }
        };
        let (parent_txid, child_txid) = (parent.compute_txid(), child.compute_txid());
        let entry = self.quotes.get_mut(id).expect("listed");
        entry.pending = Some(Pending {
            parent_txid,
            child_txid,
            coin,
        });
        // on an error, the next pass finds out whether the node took the package
        self.bitcoind_rpc.submit_package(parent, &child)?;
        entry.pending = None;
        Ok(TransferState::Submitted {
            parent_txid,
            child_txid,
        })
    }
}

fn double_spent(input: usize) -> TransferState {
    TransferState::Unpaid(Reject::InputMissing(input).to_string())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}
