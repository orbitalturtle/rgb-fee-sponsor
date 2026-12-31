//! The BTC that pays for children. PoC: one P2WPKH key; each child takes one confirmed UTXO,
//! since TRUC allows no unconfirmed ancestor besides the parent. A large coin is split into many
//! ahead of time, so that there is one for each child.

use std::{collections::HashSet, time::Instant};

use rgb_lib::bitcoin::{
    Address, Amount, CompressedPublicKey, EcdsaSighashType, Network, OutPoint, PrivateKey,
    Sequence, Transaction, TxIn, TxOut, Txid, Witness,
    absolute::LockTime,
    ecdsa,
    hashes::{Hash, sha256},
    secp256k1::{Message, Secp256k1, SecretKey},
    sighash::SighashCache,
    transaction::Version,
};

use crate::{Error, rpc::BitcoindRpc, store::Store};

/// Upper bounds on the parts of a P2WPKH TX, in vbytes.
const TX_VSIZE: u64 = 12;
const INPUT_VSIZE: u64 = 69;
const OUTPUT_VSIZE: u64 = 31;

/// Small coins one fan-out cleans up.
const MAX_SMALL_INPUTS: usize = 50;

/// After a listing, the pool waits this many times as long as it took before a transfer can cause the
/// next one: on mainnet each can take minutes.
const LISTING_PAUSE: u32 = 10;

/// The free coins the pool aims for.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    /// how many: one for each transfer that can be in flight
    pub coins: usize,
    /// what each is worth, enough to pay for the largest package at a high fee rate
    pub coin_value: Amount,
}

/// A pool UTXO reserved for one child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coin {
    pub outpoint: OutPoint,
    pub value: Amount,
}

pub struct Pool {
    network: Network,
    secret: SecretKey,
    public: CompressedPublicKey,
    address: Address,
    target: Target,
    /// the confirmed coins when they were last listed
    known: Vec<Coin>,
    /// no listing for a transfer before this
    next_listing: Option<Instant>,
    /// coins in use by a child or a fan-out
    reserved: HashSet<OutPoint>,
    /// the last fan-out, until it confirms
    fan_out: Option<FanOut>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FanOut {
    pub inputs: Vec<Coin>,
    /// coins of the target value the first version makes
    pub coins: usize,
    /// each replaces the one before. The node may not have accepted the last one
    pub versions: Vec<Split>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Split {
    pub txid: Txid,
    /// sat/vB it pays
    pub fee_rate: u64,
}

impl Pool {
    /// The network its coins are on.
    pub fn network(&self) -> Network {
        self.network
    }

    /// A pool whose key is derived from `seed` (PoC: the service will use the enclave signer).
    pub fn from_seed(seed: &[u8], network: Network, target: Target) -> Self {
        let secret = SecretKey::from_slice(sha256::Hash::hash(seed).as_byte_array())
            .expect("a SHA-256 is a valid key");
        let public = CompressedPublicKey::from_private_key(
            &Secp256k1::new(),
            &PrivateKey::new(secret, network),
        )
        .expect("compressed");
        let address = Address::p2wpkh(&public, network);
        Self {
            network,
            secret,
            public,
            address,
            target,
            known: vec![],
            next_listing: None,
            reserved: HashSet::new(),
            fan_out: None,
        }
    }

    /// Go on after a restart: `coins` are in use by children, and `fan_out` waits for a block.
    pub(crate) fn restore(&mut self, coins: impl Iterator<Item = Coin>, fan_out: Option<FanOut>) {
        self.reserved.extend(coins.map(|c| c.outpoint));
        let inputs = fan_out.iter().flat_map(|f| &f.inputs);
        self.reserved.extend(inputs.map(|c| c.outpoint));
        self.fan_out = fan_out;
    }

    /// The witness of input `index` of `tx`, which spends `coin`.
    pub(crate) fn sign(&self, tx: &Transaction, index: usize, coin: &Coin) -> Witness {
        let sighash = SighashCache::new(tx)
            .p2wpkh_signature_hash(
                index,
                &self.address.script_pubkey(),
                coin.value,
                EcdsaSighashType::All,
            )
            .expect("the input exists and the script is P2WPKH");
        let signature = ecdsa::Signature {
            signature: Secp256k1::new().sign_ecdsa(&Message::from(sighash), &self.secret),
            sighash_type: EcdsaSighashType::All,
        };
        Witness::p2wpkh(&signature, &self.public.0)
    }

    /// Where to send BTC to fund the pool.
    pub fn target(&self) -> Target {
        self.target
    }

    pub fn address(&self) -> &Address {
        &self.address
    }

    /// Whether a free confirmed UTXO of at least `min` is there for one child.
    pub fn has_coin(&mut self, bitcoind_rpc: &BitcoindRpc, min: Amount) -> Result<bool, Error> {
        Ok(self.find(bitcoind_rpc, min, min)?.is_some())
    }

    /// Like `has_coin`, but only looks among the known coins, so it never reads the UTXO set.
    pub fn has_known_coin(
        &mut self,
        bitcoind_rpc: &BitcoindRpc,
        min: Amount,
    ) -> Result<bool, Error> {
        Ok(self.find_confirmed(bitcoind_rpc, min, min)?.is_some())
    }

    /// How many known coins of at least `min` no child uses. Doesn't ask the node whether they are
    /// still there. Coins below the target value don't count, since a split may take them.
    pub fn count_known(&self, min: Amount) -> usize {
        let min = min.max(self.target.coin_value);
        self.free().filter(|c| c.value >= min).count()
    }

    /// Whether the last listing is long enough ago for another one.
    pub fn can_list(&self) -> bool {
        self.next_listing.is_none_or(|at| Instant::now() >= at)
    }

    /// Whether a fan-out waits for a block.
    pub fn is_splitting(&self) -> bool {
        self.fan_out.is_some()
    }

    /// Reserve a confirmed UTXO of at least `min`, and of `wanted` if possible, that no other child
    /// uses.
    pub fn take(
        &mut self,
        bitcoind_rpc: &BitcoindRpc,
        min: Amount,
        wanted: Amount,
    ) -> Result<Coin, Error> {
        let coin = self
            .find(bitcoind_rpc, min, wanted)?
            .ok_or(Error::NoFunds(min.to_sat()))?;
        self.reserved.insert(coin.outpoint);
        Ok(coin)
    }

    /// Give back a coin whose child was not submitted.
    pub fn release(&mut self, coin: &Coin) {
        self.reserved.remove(&coin.outpoint);
    }

    /// Forget a coin that a confirmed TX spent: released, it would count as free until the next
    /// listing. A reorg may bring it back, and the next listing with it.
    pub fn spent(&mut self, coin: &Coin) {
        self.reserved.remove(&coin.outpoint);
        self.known.retain(|c| c.outpoint != coin.outpoint);
    }

    /// See `find_known`. Looks among the known coins first, since listing them reads the node's
    /// whole UTXO set.
    fn find(
        &mut self,
        bitcoind_rpc: &BitcoindRpc,
        min: Amount,
        wanted: Amount,
    ) -> Result<Option<Coin>, Error> {
        if let Some(coin) = self.find_confirmed(bitcoind_rpc, min, wanted)? {
            return Ok(Some(coin));
        }
        if !self.can_list() {
            return Ok(None);
        }
        self.list(bitcoind_rpc)?;
        Ok(self.find_known(min, wanted))
    }

    /// Like `find`, but only among the known coins. Forgets those that are gone.
    fn find_confirmed(
        &mut self,
        bitcoind_rpc: &BitcoindRpc,
        min: Amount,
        wanted: Amount,
    ) -> Result<Option<Coin>, Error> {
        while let Some(coin) = self.find_known(min, wanted) {
            let info = bitcoind_rpc.get_tx_out(&coin.outpoint)?;
            if info.is_some_and(|i| i.confirmations > 0) {
                return Ok(Some(coin));
            }
            // a reorg can undo a known coin
            self.known.retain(|c| c.outpoint != coin.outpoint);
        }
        Ok(None)
    }

    /// The smallest free coin of at least `wanted`, or else the largest of at least `min`. A much
    /// larger one only if there is no other: it is the reserve to split, and would be locked up
    /// until the child confirms.
    fn find_known(&self, min: Amount, wanted: Amount) -> Option<Coin> {
        let reserve = wanted
            .max(self.target.coin_value)
            .to_sat()
            .saturating_mul(2);
        let usable = || self.free().filter(|c| c.value >= min);
        let ordinary = || usable().filter(|c| c.value.to_sat() <= reserve);
        ordinary()
            .filter(|c| c.value >= wanted)
            .min_by_key(|c| c.value)
            .or_else(|| ordinary().max_by_key(|c| c.value))
            .or_else(|| usable().min_by_key(|c| c.value))
    }

    fn free(&self) -> impl Iterator<Item = Coin> {
        self.known
            .iter()
            .filter(|c| !self.reserved.contains(&c.outpoint))
            .copied()
    }

    fn list(&mut self, bitcoind_rpc: &BitcoindRpc) -> Result<(), Error> {
        let started = Instant::now();
        let listed = bitcoind_rpc.confirmed_unspents(&self.address.to_string());
        self.next_listing = Some(Instant::now() + LISTING_PAUSE * started.elapsed());
        self.known = listed?
            .into_iter()
            .map(|(outpoint, value)| Coin { outpoint, value })
            .collect();
        Ok(())
    }

    /// Split a large coin into coins of the target value if fewer than half of the target number
    /// are free, together with the coins too small to be useful. The new coins count once they
    /// confirm. If they haven't yet, raise the fee to `fee_rate`. Returns the TX sent, if any.
    pub fn refill(
        &mut self,
        bitcoind_rpc: &BitcoindRpc,
        store: &mut Store,
        fee_rate: u64,
    ) -> Result<Option<Txid>, Error> {
        // after a restart we know no coins yet, and those the fan-out left alone are free. Its own
        // inputs are listed until it confirms, so this happens once
        if self.fan_out.is_some() && self.known.is_empty() && self.can_list() {
            self.list(bitcoind_rpc)?;
        }
        if let Some(last) = &self.fan_out {
            // the version the node has: at most one, since they replace each other
            let mut live = None;
            for split in &last.versions {
                if let Some(confirmations) = bitcoind_rpc.tx_confirmations(&split.txid)? {
                    live = Some((split.fee_rate, confirmations));
                }
            }
            match live {
                Some((paid, 0)) if fee_rate > paid => {
                    return self.raise_fan_out(bitcoind_rpc, store, fee_rate);
                }
                Some((_, 0)) => return Ok(None),
                Some(_) => {
                    store.save_split(None)?;
                    self.fan_out = None;
                }
                // the node refused or dropped it: its inputs are free again
                None => self.free_fan_out(store)?,
            }
        }
        self.list(bitcoind_rpc)?;
        let free: Vec<Coin> = self.free().collect();
        let Some((inputs, tx, coins)) = self.fan_out(&free, fee_rate) else {
            return Ok(None);
        };
        let txid = tx.compute_txid();
        let fan_out = FanOut {
            inputs,
            coins,
            versions: vec![Split { txid, fee_rate }],
        };
        store.save_split(Some(&fan_out))?;
        self.reserved
            .extend(fan_out.inputs.iter().map(|c| c.outpoint));
        self.fan_out = Some(fan_out);
        if let Err(e) = bitcoind_rpc.send_raw_transaction(&tx) {
            // if we can't tell whether the node took it, the next refill finds out
            if let Ok(None) = bitcoind_rpc.tx_confirmations(&txid) {
                self.free_fan_out(store)?;
            }
            return Err(e);
        }
        Ok(Some(txid))
    }

    /// Forget a fan-out that the node doesn't have: its inputs are free again.
    fn free_fan_out(&mut self, store: &mut Store) -> Result<(), Error> {
        store.save_split(None)?;
        for coin in self.fan_out.take().into_iter().flat_map(|f| f.inputs) {
            self.reserved.remove(&coin.outpoint);
        }
        Ok(())
    }

    /// The fan-out that brings the `free` coins up to the target, if it's needed and possible: what
    /// it spends, the TX, and how many coins of the target value it makes.
    fn fan_out(&self, free: &[Coin], fee_rate: u64) -> Option<(Vec<Coin>, Transaction, usize)> {
        let (mut large, mut small): (Vec<Coin>, Vec<Coin>) =
            free.iter().partition(|c| c.value >= self.target.coin_value);
        if large.len() * 2 >= self.target.coins {
            return None;
        }
        // the largest coin is split and the others stay free meanwhile
        large.sort_by_key(|c| c.value);
        let split = large.pop();
        small.retain(|c| c.value.to_sat() > INPUT_VSIZE.saturating_mul(fee_rate));
        small.sort_by_key(|c| std::cmp::Reverse(c.value));
        small.truncate(MAX_SMALL_INPUTS);
        let inputs: Vec<Coin> = split.into_iter().chain(small).collect();
        let missing = self.target.coins - large.len();
        let (tx, coins) = self.fan_out_tx(&inputs, missing, fee_rate)?;
        // splitting a coin in one gains nothing
        (coins > split.iter().count()).then_some((inputs, tx, coins))
    }

    /// Replace a fan-out that waits for a block with one that pays `fee_rate`.
    fn raise_fan_out(
        &mut self,
        bitcoind_rpc: &BitcoindRpc,
        store: &mut Store,
        fee_rate: u64,
    ) -> Result<Option<Txid>, Error> {
        let mut last = self.fan_out.clone().expect("waiting");
        // it may make fewer coins, to pay the higher fee
        let Some((tx, _)) = self.fan_out_tx(&last.inputs, last.coins, fee_rate) else {
            return Ok(None);
        };
        let txid = tx.compute_txid();
        if !last.versions.iter().any(|v| v.txid == txid) {
            last.versions.push(Split { txid, fee_rate });
            store.save_split(Some(&last))?;
            self.fan_out = Some(last);
        }
        // on an error, e.g. because it doesn't pay enough more, the next refill tries again
        bitcoind_rpc.send_raw_transaction(&tx)?;
        Ok(Some(txid))
    }

    /// The TX that turns `inputs` into as many coins of the target value as they can pay for, up to
    /// `max_coins`, and how many those are. `None` if not even one.
    fn fan_out_tx(
        &self,
        inputs: &[Coin],
        max_coins: usize,
        fee_rate: u64,
    ) -> Option<(Transaction, usize)> {
        let total: u64 = inputs.iter().map(|c| c.value.to_sat()).sum();
        let coin_value = self.target.coin_value.to_sat();
        let fee = |outputs: u64| {
            fee_rate.saturating_mul(
                TX_VSIZE + INPUT_VSIZE * inputs.len() as u64 + OUTPUT_VSIZE * outputs,
            )
        };
        // one output more for the change
        let coins = (1..=max_coins as u64)
            .rev()
            .find(|n| n.saturating_mul(coin_value).saturating_add(fee(n + 1)) <= total)?;
        let script = self.address.script_pubkey();
        let output = |value| TxOut {
            value,
            script_pubkey: script.clone(),
        };
        let mut outputs = vec![output(self.target.coin_value); coins as usize];
        let change = Amount::from_sat(total - coins * coin_value - fee(coins + 1));
        if change >= script.minimal_non_dust() {
            outputs.push(output(change));
        }
        let mut tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: inputs
                .iter()
                .map(|c| TxIn {
                    previous_output: c.outpoint,
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    ..Default::default()
                })
                .collect(),
            output: outputs,
        };
        for (i, coin) in inputs.iter().enumerate() {
            tx.input[i].witness = self.sign(&tx, i, coin);
        }
        Some((tx, coins as usize))
    }
}

/// A pool that knows confirmed coins of `values`, as if it had listed them.
#[cfg(test)]
pub(crate) fn with_known(target: Target, values: &[u64]) -> Pool {
    let mut pool = Pool::from_seed(b"pool", Network::Regtest, target);
    pool.known = values
        .iter()
        .enumerate()
        .map(|(i, v)| Coin {
            outpoint: OutPoint::new(Hash::all_zeros(), i as u32),
            value: Amount::from_sat(*v),
        })
        .collect();
    pool
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: Target = Target {
        coins: 10,
        coin_value: Amount::from_sat(10_000),
    };

    fn split(values: &[u64]) -> Option<(Vec<u64>, Vec<u64>)> {
        let pool = Pool::from_seed(b"pool", Network::Regtest, TARGET);
        let free: Vec<Coin> = values
            .iter()
            .enumerate()
            .map(|(i, v)| Coin {
                outpoint: OutPoint::new(Hash::all_zeros(), i as u32),
                value: Amount::from_sat(*v),
            })
            .collect();
        let (_, tx, _) = pool.fan_out(&free, 2)?;
        let spent: Vec<u64> = tx
            .input
            .iter()
            .map(|i| values[i.previous_output.vout as usize])
            .collect();
        let made: Vec<u64> = tx.output.iter().map(|o| o.value.to_sat()).collect();
        let fee = spent.iter().sum::<u64>() - made.iter().sum::<u64>();
        let vsize = tx.vsize() as u64;
        // at least the fee rate, and at most a dust output more
        assert!((2 * vsize..2 * vsize + 400).contains(&fee), "{fee} {vsize}");
        Some((spent, made))
    }

    #[test]
    fn splits_the_largest_coin_up_to_the_target() {
        let (spent, made) = split(&[1_000_000]).unwrap();
        assert_eq!(spent, [1_000_000]);
        assert_eq!(made.len(), 11);
        assert!(made[..10].iter().all(|v| *v == 10_000));

        // only what is missing, leaving the other coins free and taking the small ones along
        let (spent, made) = split(&[10_000, 12_000, 500_000, 3_000, 100]).unwrap();
        assert_eq!(spent, [500_000, 3_000]);
        assert_eq!(made.len(), 9);
    }

    #[test]
    fn splits_as_far_as_the_funds_go() {
        let (_, made) = split(&[35_000]).unwrap();
        assert_eq!(made[..3], [10_000; 3]);
        // small coins merge into a useful one
        let (spent, made) = split(&[6_000, 7_000]).unwrap();
        assert_eq!(spent, [7_000, 6_000]);
        assert_eq!(made[0], 10_000);
    }

    #[test]
    fn leaves_the_pool_alone_if_there_is_nothing_to_gain() {
        assert!(split(&[10_000; 5]).is_none());
        assert!(split(&[15_000]).is_none());
        assert!(split(&[5_000]).is_none());
        assert!(split(&[]).is_none());
    }

    #[test]
    fn a_child_takes_a_coin_with_room_but_not_the_reserve() {
        let found = |values: &[u64], min, wanted| {
            let pool = with_known(TARGET, values);
            let coin = pool.find_known(Amount::from_sat(min), Amount::from_sat(wanted));
            coin.map(|c| c.value.to_sat())
        };
        // the smallest with room to raise the fee
        assert_eq!(found(&[3_000, 12_000, 9_000], 2_000, 9_000), Some(9_000));
        // not the reserve, even if the others have less room
        assert_eq!(
            found(&[900_000, 9_000, 10_000], 2_000, 10_200),
            Some(10_000)
        );
        // unless nothing else can pay
        assert_eq!(
            found(&[900_000, 800_000, 1_000], 2_000, 10_200),
            Some(800_000)
        );
        assert_eq!(found(&[1_000], 2_000, 10_200), None);
    }

    #[test]
    fn a_spent_coin_is_no_longer_counted() {
        let mut pool = with_known(TARGET, &[10_000, 10_000]);
        let coin = pool.known[0];
        pool.reserved.insert(coin.outpoint);
        assert_eq!(pool.count_known(Amount::from_sat(10_000)), 1);
        // our child confirmed: the coin is gone, not free again
        pool.spent(&coin);
        assert_eq!(pool.count_known(Amount::from_sat(10_000)), 1);
    }

    #[test]
    fn a_coin_a_split_may_take_is_not_counted() {
        // a child's change, large enough for a small quote but below the target value
        let pool = with_known(TARGET, &[10_000, 9_000]);
        assert_eq!(pool.count_known(Amount::from_sat(5_000)), 1);
    }
}
