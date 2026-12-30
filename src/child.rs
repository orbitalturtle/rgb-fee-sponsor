//! The child: spends the parent's P2A output and one pool UTXO, and pays for the whole package and
//! any top-up for the sender. Also the TXs that send a top-up on its own, or a coin back to the pool.

use rgb_lib::bitcoin::{
    Amount, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, absolute::LockTime,
    transaction::Version,
};

use crate::{
    Error,
    pool::{Coin, Pool},
};

/// Build and sign a version 3 child paying `fee` for the package, and `topup` if any; the change
/// goes back to the pool.
pub fn build_child(
    parent: &Transaction,
    coin: &Coin,
    pool: &Pool,
    fee: Amount,
    topup: Option<&TxOut>,
) -> Result<Transaction, Error> {
    let anchor = parent.output.len() - 1;
    if parent.output[anchor].script_pubkey != ScriptBuf::new_p2a() {
        return Err(Error::Child("last parent output is not P2A".into()));
    }
    let pool_script = pool.address().script_pubkey();
    let topup_value = topup.map_or(Amount::ZERO, |t| t.value);
    let change = (coin.value + parent.output[anchor].value)
        .checked_sub(fee)
        .and_then(|c| c.checked_sub(topup_value))
        .filter(|c| *c >= pool_script.minimal_non_dust())
        .ok_or_else(|| Error::Child(format!("coin of {} cannot pay {fee}", coin.value)))?;
    let mut child = Transaction {
        version: Version(3),
        lock_time: LockTime::ZERO,
        input: vec![
            TxIn {
                previous_output: OutPoint::new(parent.compute_txid(), anchor as u32),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                ..Default::default()
            },
            TxIn {
                previous_output: coin.outpoint,
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                ..Default::default()
            },
        ],
        output: vec![TxOut {
            value: change,
            script_pubkey: pool_script,
        }],
    };
    child.output.extend(topup.cloned());
    child.input[1].witness = pool.sign(&child, 1, coin);
    Ok(child)
}

/// Only used when the parent confirmed with a competing child instead of ours: the top-up was an
/// output of our child, so the sender still needs to get it. Builds and signs a TX that sends
/// `topup` from `coin`, paying `fee`; the change goes back to the pool.
pub fn build_topup(
    coin: &Coin,
    pool: &Pool,
    topup: &TxOut,
    fee: Amount,
) -> Result<Transaction, Error> {
    spend_coin(coin, pool, Some(topup), fee)
}

/// Sends `coin` back to the pool, paying `fee`: once that confirms, no child that spends it can.
pub fn build_reclaim(coin: &Coin, pool: &Pool, fee: Amount) -> Result<Transaction, Error> {
    spend_coin(coin, pool, None, fee)
}

/// A signed TX that spends only `coin`: on `payment` if any, and the change goes back to the pool.
fn spend_coin(
    coin: &Coin,
    pool: &Pool,
    payment: Option<&TxOut>,
    fee: Amount,
) -> Result<Transaction, Error> {
    let pool_script = pool.address().script_pubkey();
    let change = coin
        .value
        .checked_sub(fee)
        .and_then(|c| c.checked_sub(payment.map_or(Amount::ZERO, |p| p.value)))
        .filter(|c| *c >= pool_script.minimal_non_dust())
        .ok_or_else(|| Error::Child(format!("coin of {} is too small", coin.value)))?;
    let change = TxOut {
        value: change,
        script_pubkey: pool_script,
    };
    let mut tx = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: coin.outpoint,
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            ..Default::default()
        }],
        output: payment.cloned().into_iter().chain([change]).collect(),
    };
    tx.input[0].witness = pool.sign(&tx, 0, coin);
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use rgb_lib::bitcoin::{Network, hashes::Hash};

    use super::*;
    use crate::{
        pool::Target,
        pricing::{CHILD_VSIZE, RECLAIM_VSIZE, TOPUP_TX_VSIZE, TOPUP_VSIZE},
    };

    #[test]
    fn pays_the_fee_within_the_priced_size() {
        let target = Target {
            coins: 1,
            coin_value: Amount::from_sat(10_000),
        };
        let pool = Pool::from_seed(b"pool", Network::Regtest, target);
        let parent = Transaction {
            version: Version(3),
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::new_p2a(),
            }],
        };
        let coin = Coin {
            outpoint: OutPoint::new(Hash::all_zeros(), 0),
            value: Amount::from_sat(10_000),
        };
        let child = build_child(&parent, &coin, &pool, Amount::from_sat(700), None).unwrap();
        assert_eq!(child.output[0].value, Amount::from_sat(9_300));
        assert!(child.vsize() as u64 <= CHILD_VSIZE);

        // the change would be dust
        assert!(build_child(&parent, &coin, &pool, Amount::from_sat(9_900), None).is_err());

        // a top-up to a P2TR address
        let topup = TxOut {
            value: Amount::from_sat(3_000),
            // OP_1 and an x-only key
            script_pubkey: ScriptBuf::from_hex(
                "512079be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            )
            .unwrap(),
        };
        let fee = Amount::from_sat(800);
        let child = build_child(&parent, &coin, &pool, fee, Some(&topup)).unwrap();
        assert_eq!(child.output[0].value, Amount::from_sat(6_200));
        assert_eq!(child.output[1], topup);
        assert!(child.vsize() as u64 <= CHILD_VSIZE + TOPUP_VSIZE);

        let tx = build_topup(&coin, &pool, &topup, Amount::from_sat(400)).unwrap();
        assert_eq!(tx.output[0], topup);
        assert_eq!(tx.output[1].value, Amount::from_sat(6_600));
        assert!(tx.vsize() as u64 <= TOPUP_TX_VSIZE);

        let tx = build_reclaim(&coin, &pool, Amount::from_sat(200)).unwrap();
        assert_eq!(tx.output.len(), 1);
        assert_eq!(tx.output[0].value, Amount::from_sat(9_800));
        assert!(tx.vsize() as u64 <= RECLAIM_VSIZE);
        assert!(build_reclaim(&coin, &pool, Amount::from_sat(9_900)).is_err());
    }
}
