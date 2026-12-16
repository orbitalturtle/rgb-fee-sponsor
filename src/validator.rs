//! The checks the Fee Sponsor runs on a released parent before spending any BTC on it. Pure
//! functions: the caller looks up the transfer and the inputs.

use rgb_lib::bitcoin::{Amount, ScriptBuf, Transaction, Txid};

use crate::rpc::TxOutInfo;

/// Why a parent is not paid for.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Reject {
    #[error("received {received}, quoted {quoted}")]
    Underpaid { received: u64, quoted: u64 },
    #[error("parent is not the TX of the transfer")]
    WrongTx,
    #[error("parent is not version 3")]
    NotV3,
    #[error("last output is not P2A")]
    NoP2a,
    #[error("vsize {vsize} above the quoted {max}")]
    TooLarge { vsize: u64, max: u64 },
    #[error("input {0} spent or unknown")]
    InputMissing(usize),
    #[error("input {0} not confirmed")]
    InputUnconfirmed(usize),
    #[error("fee is {0} sats, not 0")]
    NonZeroFee(u64),
    #[error("outputs are worth more than the inputs")]
    InvalidOutputs,
}

/// What the Fee Sponsor's wallet received for the quote's invoice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// asset units received, of the quoted asset
    pub amount: u64,
    /// txid of the transfer
    pub txid: Option<Txid>,
}

/// Check a released parent against its quote. `inputs` holds the node's view of each input,
/// in order (`None` if spent or unknown).
pub fn check_parent(
    parent: &Transaction,
    quoted_fee: u64,
    max_vsize: u64,
    received: &Received,
    inputs: &[Option<TxOutInfo>],
) -> Result<(), Reject> {
    if received.amount < quoted_fee {
        return Err(Reject::Underpaid {
            received: received.amount,
            quoted: quoted_fee,
        });
    }
    if received.txid != Some(parent.compute_txid()) {
        return Err(Reject::WrongTx);
    }
    if parent.version.0 != 3 {
        return Err(Reject::NotV3);
    }
    if parent.output.last().map(|o| &o.script_pubkey) != Some(&ScriptBuf::new_p2a()) {
        return Err(Reject::NoP2a);
    }
    let vsize = parent.vsize() as u64;
    if vsize > max_vsize {
        return Err(Reject::TooLarge {
            vsize,
            max: max_vsize,
        });
    }
    let mut in_value = Amount::ZERO;
    for (i, input) in inputs.iter().enumerate() {
        in_value += input.ok_or(Reject::InputMissing(i))?.value;
    }
    if inputs.len() != parent.input.len() {
        return Err(Reject::InputMissing(inputs.len()));
    }
    // the sender sets these values: their sum may not even fit
    let out_value = parent
        .output
        .iter()
        .try_fold(Amount::ZERO, |sum, o| sum.checked_add(o.value))
        .ok_or(Reject::InvalidOutputs)?;
    match in_value.checked_sub(out_value) {
        None => return Err(Reject::InvalidOutputs),
        Some(Amount::ZERO) => {}
        Some(fee) => return Err(Reject::NonZeroFee(fee.to_sat())),
    }
    // last, since it is the only reason that can go away
    match inputs
        .iter()
        .position(|i| i.is_some_and(|info| info.confirmations == 0))
    {
        Some(i) => Err(Reject::InputUnconfirmed(i)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use rgb_lib::bitcoin::{
        OutPoint, TxIn, TxOut, absolute::LockTime, hashes::Hash, transaction::Version,
    };

    use super::*;

    const IN: Amount = Amount::from_sat(10_000);

    fn parent() -> Transaction {
        Transaction {
            version: Version(3),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Hash::all_zeros(), 0),
                ..Default::default()
            }],
            output: vec![
                TxOut {
                    value: IN,
                    script_pubkey: ScriptBuf::new_op_return([0u8; 32]),
                },
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: ScriptBuf::new_p2a(),
                },
            ],
        }
    }

    fn ok_input() -> Option<TxOutInfo> {
        Some(TxOutInfo {
            value: IN,
            confirmations: 1,
        })
    }

    fn paid(tx: &Transaction, amount: u64) -> Received {
        Received {
            amount,
            txid: Some(tx.compute_txid()),
        }
    }

    fn check(
        tx: &Transaction,
        received: &Received,
        inputs: &[Option<TxOutInfo>],
    ) -> Result<(), Reject> {
        check_parent(tx, 100, 1_000, received, inputs)
    }

    #[test]
    fn accepts_a_good_parent() {
        let tx = parent();
        assert_eq!(check(&tx, &paid(&tx, 100), &[ok_input()]), Ok(()));
    }

    #[test]
    fn rejects_each_failed_check() {
        let tx = parent();
        assert!(matches!(
            check(&tx, &paid(&tx, 99), &[ok_input()]),
            Err(Reject::Underpaid { .. })
        ));
        let other = Received {
            amount: 100,
            txid: Some(Hash::all_zeros()),
        };
        assert_eq!(check(&tx, &other, &[ok_input()]), Err(Reject::WrongTx));

        let mut v2 = parent();
        v2.version = Version(2);
        assert_eq!(
            check(&v2, &paid(&v2, 100), &[ok_input()]),
            Err(Reject::NotV3)
        );

        let mut no_anchor = parent();
        no_anchor.output.pop();
        assert_eq!(
            check(&no_anchor, &paid(&no_anchor, 100), &[ok_input()]),
            Err(Reject::NoP2a)
        );

        assert!(matches!(
            check_parent(&tx, 100, 10, &paid(&tx, 100), &[ok_input()]),
            Err(Reject::TooLarge { .. })
        ));
        assert_eq!(
            check(&tx, &paid(&tx, 100), &[None]),
            Err(Reject::InputMissing(0))
        );
        let unconfirmed = Some(TxOutInfo {
            value: IN,
            confirmations: 0,
        });
        assert_eq!(
            check(&tx, &paid(&tx, 100), &[unconfirmed]),
            Err(Reject::InputUnconfirmed(0))
        );
        // a reason that can't go away comes first
        let unconfirmed_with_fee = Some(TxOutInfo {
            value: IN + Amount::from_sat(300),
            confirmations: 0,
        });
        assert_eq!(
            check(&tx, &paid(&tx, 100), &[unconfirmed_with_fee]),
            Err(Reject::NonZeroFee(300))
        );
        let more = Some(TxOutInfo {
            value: IN + Amount::from_sat(300),
            confirmations: 1,
        });
        assert_eq!(
            check(&tx, &paid(&tx, 100), &[more]),
            Err(Reject::NonZeroFee(300))
        );

        let mut too_much = parent();
        too_much.output[0].value = IN + Amount::ONE_SAT;
        let mut overflow = parent();
        overflow.output[0].value = Amount::from_sat(u64::MAX);
        overflow.output[1].value = IN + Amount::ONE_SAT;
        for tx in [too_much, overflow] {
            assert_eq!(
                check(&tx, &paid(&tx, 100), &[ok_input()]),
                Err(Reject::InvalidOutputs)
            );
        }
    }
}
