//! What the Fee Sponsor charges: the package (parent + child) at the fee rate, in the asset.

use crate::Error;

/// Upper bound on the child's vsize: the P2A input, one P2WPKH pool input and one P2WPKH change
/// output come to about 151 vB.
pub const CHILD_VSIZE: u64 = 160;

/// What a top-up adds to our child in the normal case, where the child pays the parent's fee and
/// also sends the sender the top-up: one more output, P2TR, the largest single-key kind.
pub const TOPUP_VSIZE: u64 = 43;

/// The fallback, in case somebody else's child gets the parent mined instead of ours: our child,
/// and the top-up output on it, can then never confirm, so we send the top-up in a TX of its own.
/// That TX needs its own pool input and change output, about 154 vB in all.
pub const TOPUP_TX_VSIZE: u64 = 160;

/// The largest version 3 (TRUC) transaction that nodes relay, in vbytes.
pub const TRUC_MAX_VSIZE: u64 = 10_000;

/// The smallest transaction that nodes relay, in bytes without witness.
pub const MIN_PARENT_VSIZE: u64 = 65;

/// PoC pricing: a fixed fee rate and a fixed asset price. The service will read the fee rate
/// from its node and the price from a feed.
#[derive(Debug, Clone, Copy)]
pub struct Pricing {
    /// the market's fee rate in sat/vB
    pub fee_rate: u64,
    /// the most we pay in sat/vB, for a package quoted when the market was lower. Limits what a fee
    /// spike can cost us. No new quotes above it
    pub max_fee_rate: u64,
    /// asset units per sat, as a fraction
    pub units_per_sat: (u64, u64),
    /// largest parent to quote for, in vbytes; `TRUC_MAX_VSIZE` applies if this is higher
    pub max_parent_vsize: u64,
    /// the most sats we send a sender with a quote, 0 for none
    pub max_topup_sats: u64,
}

impl Pricing {
    /// The largest parent to quote for, in vbytes.
    pub fn max_vsize(&self) -> u64 {
        self.max_parent_vsize.min(TRUC_MAX_VSIZE)
    }

    /// Refuse a parent too large to sponsor.
    pub fn check_parent_vsize(&self, vsize: u64) -> Result<(), Error> {
        let max = self.max_vsize();
        if vsize > max {
            return Err(Error::ParentTooLarge { vsize, max });
        }
        Ok(())
    }

    /// Refuse to quote while the market is above our limit: the package would not confirm in time.
    pub fn check_fee_rate(&self) -> Result<(), Error> {
        if self.fee_rate > self.max_fee_rate {
            return Err(Error::FeeRateTooHigh {
                fee_rate: self.fee_rate,
                max: self.max_fee_rate,
            });
        }
        Ok(())
    }

    /// The fee rate a package pays now, in sat/vB.
    pub fn paid_fee_rate(&self) -> u64 {
        self.fee_rate.min(self.max_fee_rate)
    }

    /// The fee in the asset for a parent of `parent_vsize` and a top-up of `topup_sats`, rounded
    /// up. Capped at `u64::MAX`, more than anybody can pay, rather than wrapping around to a small
    /// fee.
    pub fn asset_fee(&self, parent_vsize: u64, topup_sats: Option<u64>) -> u64 {
        let (num, den) = self.units_per_sat;
        let sats = package_sats(self.fee_rate, parent_vsize, topup_sats.is_some())
            .saturating_add(topup_sats.unwrap_or(0));
        let fee = (u128::from(sats) * u128::from(num)).div_ceil(u128::from(den));
        u64::try_from(fee).unwrap_or(u64::MAX)
    }
}

/// Fee in sats the child pays for a parent of `parent_vsize`, since the parent pays none. With a
/// top-up the child is larger.
pub fn package_sats(fee_rate: u64, parent_vsize: u64, topup: bool) -> u64 {
    let child_vsize = CHILD_VSIZE + if topup { TOPUP_VSIZE } else { 0 };
    fee_rate.saturating_mul(parent_vsize.saturating_add(child_vsize))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_the_package_and_rounds_up() {
        let p = Pricing {
            fee_rate: 2,
            max_fee_rate: 50,
            units_per_sat: (1, 3),
            max_parent_vsize: 1_000,
            max_topup_sats: 10_000,
        };
        assert_eq!(package_sats(p.fee_rate, 200, false), 720);
        assert_eq!(p.asset_fee(200, None), 240);
        assert_eq!(p.asset_fee(201, None), 241);
        // a top-up adds its sats and its output
        assert_eq!(package_sats(p.fee_rate, 200, true), 806);
        assert_eq!(p.asset_fee(200, Some(3_000)), 1_269);

        // an asset with many decimals
        let mut p = p;
        p.units_per_sat = (u64::MAX / 100, 1);
        assert_eq!(p.asset_fee(200, None), u64::MAX);
        p.units_per_sat = (u64::MAX, u64::MAX);
        assert_eq!(p.asset_fee(200, None), 720);
    }

    #[test]
    fn limits_the_parent_size() {
        let mut p = Pricing {
            fee_rate: 2,
            max_fee_rate: 50,
            units_per_sat: (1, 1),
            max_parent_vsize: 1_000,
            max_topup_sats: 10_000,
        };
        assert!(p.check_parent_vsize(1_000).is_ok());
        assert!(matches!(
            p.check_parent_vsize(1_001),
            Err(Error::ParentTooLarge {
                vsize: 1_001,
                max: 1_000
            })
        ));
        // the configured limit cannot go past what nodes relay
        p.max_parent_vsize = u64::MAX;
        assert!(p.check_parent_vsize(TRUC_MAX_VSIZE).is_ok());
        assert!(p.check_parent_vsize(TRUC_MAX_VSIZE + 1).is_err());
    }

    #[test]
    fn limits_the_fee_rate() {
        let mut p = Pricing {
            fee_rate: 50,
            max_fee_rate: 50,
            units_per_sat: (1, 1),
            max_parent_vsize: 1_000,
            max_topup_sats: 10_000,
        };
        assert!(p.check_fee_rate().is_ok());
        p.fee_rate = 51;
        assert!(matches!(
            p.check_fee_rate(),
            Err(Error::FeeRateTooHigh { .. })
        ));
        assert_eq!(p.paid_fee_rate(), 50);
    }
}
