//! The child: spends the parent's P2A output and one pool UTXO, and pays for the whole package.

use rgb_lib::bitcoin::{
    Amount, EcdsaSighashType, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Witness,
    absolute::LockTime,
    ecdsa,
    secp256k1::{Message, Secp256k1},
    sighash::SighashCache,
    transaction::Version,
};

use crate::{
    Error,
    pool::{Coin, Pool},
};

/// Build and sign a version 3 child paying `fee` for the package; the change goes back to the
/// pool.
pub fn build_child(
    parent: &Transaction,
    coin: &Coin,
    pool: &Pool,
    fee: Amount,
) -> Result<Transaction, Error> {
    let anchor = parent.output.len() - 1;
    if parent.output[anchor].script_pubkey != ScriptBuf::new_p2a() {
        return Err(Error::Child("last parent output is not P2A".into()));
    }
    let pool_script = pool.address().script_pubkey();
    let change = (coin.value + parent.output[anchor].value)
        .checked_sub(fee)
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
            script_pubkey: pool_script.clone(),
        }],
    };
    let sighash = SighashCache::new(&child)
        .p2wpkh_signature_hash(1, &pool_script, coin.value, EcdsaSighashType::All)
        .map_err(|e| Error::Child(e.to_string()))?;
    let signature = ecdsa::Signature {
        signature: Secp256k1::new().sign_ecdsa(&Message::from(sighash), &pool.secret),
        sighash_type: EcdsaSighashType::All,
    };
    child.input[1].witness = Witness::p2wpkh(&signature, &pool.public.0);
    Ok(child)
}

#[cfg(test)]
mod tests {
    use rgb_lib::bitcoin::{Network, hashes::Hash};

    use super::*;
    use crate::pricing::CHILD_VSIZE;

    #[test]
    fn pays_the_fee_within_the_priced_size() {
        let pool = Pool::from_seed(b"pool", Network::Regtest);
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
        let child = build_child(&parent, &coin, &pool, Amount::from_sat(700)).unwrap();
        assert_eq!(child.output[0].value, Amount::from_sat(9_300));
        assert!(child.vsize() as u64 <= CHILD_VSIZE);

        // the change would be dust
        assert!(build_child(&parent, &coin, &pool, Amount::from_sat(9_900)).is_err());
    }
}
