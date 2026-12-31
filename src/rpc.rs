//! A minimal Bitcoin Core JSON-RPC client: the calls the Fee Sponsor needs.

use std::time::Duration;

use base64::Engine;
use rgb_lib::bitcoin::{Amount, OutPoint, Transaction, Txid, consensus::encode::serialize_hex};
use serde_json::{Value, json};

use crate::Error;

/// How long to wait for a reply, so that a stuck node cannot block the loop forever. Long, since
/// `scantxoutset` reads the whole UTXO set.
const TIMEOUT: Duration = Duration::from_secs(300);

/// A Bitcoin Core node, on 29+ for TRUC, P2A and ephemeral dust relay. It needs `-txindex`, to
/// look up the packages once they are confirmed.
pub struct BitcoindRpc {
    url: String,
    auth: String,
}

/// An unspent output as the node reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxOutInfo {
    pub value: Amount,
    /// 0 while in the mempool
    pub confirmations: u64,
}

impl BitcoindRpc {
    pub fn new(url: &str, user: &str, password: &str) -> Self {
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        Self {
            url: url.to_string(),
            auth: format!("Basic {token}"),
        }
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        let body =
            json!({"jsonrpc": "1.0", "id": "fee-sponsor", "method": method, "params": params});
        let res = match ureq::post(&self.url)
            .timeout(TIMEOUT)
            .set("Authorization", &self.auth)
            .send_json(body)
        {
            Ok(res) => res,
            // bitcoind answers RPC errors with an HTTP error status and a JSON body
            Err(ureq::Error::Status(_, res)) => res,
            Err(e) => return Err(Error::Rpc(format!("{method}: {e}"))),
        };
        let mut reply: Value = res
            .into_json()
            .map_err(|e| Error::Rpc(format!("{method}: {e}")))?;
        if !reply["error"].is_null() {
            return Err(Error::Rpc(format!("{method}: {}", reply["error"])));
        }
        Ok(reply["result"].take())
    }

    /// The output if it is unspent, counting the mempool.
    pub fn get_tx_out(&self, outpoint: &OutPoint) -> Result<Option<TxOutInfo>, Error> {
        self.tx_out(outpoint, true)
    }

    /// Like `get_tx_out`, but as if the mempool were empty: an output a TX in the mempool spends
    /// is still there.
    pub fn get_tx_out_in_chain(&self, outpoint: &OutPoint) -> Result<Option<TxOutInfo>, Error> {
        self.tx_out(outpoint, false)
    }

    fn tx_out(&self, outpoint: &OutPoint, mempool: bool) -> Result<Option<TxOutInfo>, Error> {
        let res = self.call(
            "gettxout",
            json!([outpoint.txid.to_string(), outpoint.vout, mempool]),
        )?;
        if res.is_null() {
            return Ok(None);
        }
        Ok(Some(TxOutInfo {
            value: btc_to_amount(&res["value"])?,
            confirmations: res["confirmations"].as_u64().unwrap_or(0),
        }))
    }

    /// Whether a TX in the mempool spends an output of `txid`, which is in the mempool too.
    pub fn has_child_in_mempool(&self, txid: &Txid) -> Result<bool, Error> {
        match self.call("getmempoolentry", json!([txid.to_string()])) {
            Ok(entry) => Ok(entry["descendantcount"].as_u64().unwrap_or(1) > 1),
            Err(Error::Rpc(e)) if e.contains("\"code\":-5,") => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The first input of `tx` that another TX has spent in a block, so that `tx` can't confirm any
    /// more.
    pub fn double_spent_input(&self, tx: &Transaction) -> Result<Option<usize>, Error> {
        for (i, input) in tx.input.iter().enumerate() {
            // by `tx` itself?
            if self.is_spent_in_chain(&input.previous_output)? {
                let confirmed = self.tx_confirmations(&tx.compute_txid())?;
                return Ok(confirmed.is_none_or(|c| c == 0).then_some(i));
            }
        }
        Ok(None)
    }

    /// Whether a TX in a block spends `outpoint`.
    pub fn is_spent_in_chain(&self, outpoint: &OutPoint) -> Result<bool, Error> {
        if self.get_tx_out_in_chain(outpoint)?.is_some() {
            return Ok(false);
        }
        // either spent or not confirmed (any more)
        let created = self.tx_confirmations(&outpoint.txid)?;
        Ok(created.is_some_and(|c| c > 0))
    }

    /// Submit a parent and its child as one package.
    pub fn submit_package(&self, parent: &Transaction, child: &Transaction) -> Result<(), Error> {
        let res = self.call(
            "submitpackage",
            json!([[serialize_hex(parent), serialize_hex(child)]]),
        )?;
        if res["package_msg"] != "success" {
            return Err(Error::Refused(res.to_string()));
        }
        Ok(())
    }

    /// Whether a `submitpackage` reply refused `tx` because a script of it fails, e.g. an invalid
    /// signature: it never becomes valid.
    pub fn script_fails(reply: &str, tx: &Transaction) -> bool {
        let Ok(reply) = serde_json::from_str::<Value>(reply) else {
            return false;
        };
        let wtxid = tx.compute_wtxid().to_string();
        // "mandatory-script-verify-flag-failed" and the like, which newer nodes rename
        reply["tx-results"][wtxid]["error"]
            .as_str()
            .is_some_and(|e| e.contains("script-verify-flag"))
    }

    pub fn send_raw_transaction(&self, tx: &Transaction) -> Result<(), Error> {
        self.call("sendrawtransaction", json!([serialize_hex(tx)]))?;
        Ok(())
    }

    /// Confirmations of a TX: `None` if unknown, 0 if in the mempool. Fails while the node is still
    /// indexing blocks or loading its mempool, since the TX may be in there.
    pub fn tx_confirmations(&self, txid: &Txid) -> Result<Option<u64>, Error> {
        // a node that has just started may not have read its mempool yet. Asked first, since it
        // may finish reading between the two calls
        let loaded = self.call("getmempoolinfo", json!([]))?["loaded"].as_bool();
        match self.call("getrawtransaction", json!([txid.to_string(), true])) {
            Ok(res) => match res["confirmations"].as_u64() {
                Some(c) if c > 0 => Ok(Some(c)),
                // with a TX index, a TX in a block that a reorg took out is still found
                _ if res["blockhash"].is_string() => {
                    let entry = self.call("getmempoolentry", json!([txid.to_string()]));
                    match entry {
                        Ok(_) => Ok(Some(0)),
                        Err(Error::Rpc(e)) if e.contains("\"code\":-5,") => Ok(None),
                        Err(e) => Err(e),
                    }
                }
                _ => Ok(Some(0)),
            },
            Err(Error::Rpc(e)) if e.contains("\"code\":-5,") && !e.contains("being indexed") => {
                match loaded {
                    Some(false) => Err(Error::Rpc("the mempool is still loading".to_string())),
                    _ => Ok(None),
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Confirmed unspent outputs paying `address`, from the node's UTXO set.
    pub fn confirmed_unspents(&self, address: &str) -> Result<Vec<(OutPoint, Amount)>, Error> {
        let res = self.call(
            "scantxoutset",
            json!(["start", [format!("addr({address})")]]),
        )?;
        let mut unspents = vec![];
        for u in res["unspents"].as_array().into_iter().flatten() {
            let outpoint = format!("{}:{}", u["txid"].as_str().unwrap_or(""), u["vout"]);
            let outpoint = outpoint
                .parse()
                .map_err(|e| Error::Rpc(format!("scantxoutset outpoint: {e}")))?;
            unspents.push((outpoint, btc_to_amount(&u["amount"])?));
        }
        Ok(unspents)
    }
}

fn btc_to_amount(v: &Value) -> Result<Amount, Error> {
    let btc = v
        .as_f64()
        .ok_or_else(|| Error::Rpc(format!("not an amount: {v}")))?;
    Amount::from_btc(btc).map_err(|e| Error::Rpc(e.to_string()))
}
