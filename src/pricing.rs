//! What the Fee Sponsor charges: the package (parent + child) at the fee rate, in the asset.

use crate::Error;

/// Upper bound on the child's vsize: the P2A input, one P2WPKH pool input and one P2WPKH change
/// output come to about 151 vB.
pub const CHILD_VSIZE: u64 = 160;

/// The largest version 3 (TRUC) transaction that nodes relay, in vbytes.
pub const TRUC_MAX_VSIZE: u64 = 10_000;

/// PoC pricing: a fixed fee rate and a fixed asset price. The service will read the fee rate
/// from its node and the price from a feed.
#[derive(Debug, Clone, Copy)]
pub struct Pricing {
    /// sat/vB the package pays
    pub fee_rate: u64,
    /// asset units per sat, as a fraction
    pub units_per_sat: (u64, u64),
    /// largest parent to quote for, in vbytes; `TRUC_MAX_VSIZE` applies if this is higher
    pub max_parent_vsize: u64,
}

impl Pricing {
    /// Refuse a parent too large to sponsor.
    pub fn check_parent_vsize(&self, vsize: u64) -> Result<(), Error> {
        let max = self.max_parent_vsize.min(TRUC_MAX_VSIZE);
        if vsize > max {
            return Err(Error::ParentTooLarge { vsize, max });
        }
        Ok(())
    }

    /// Sats the child pays for a parent of `parent_vsize`, since the parent pays none.
    pub fn package_sats(&self, parent_vsize: u64) -> u64 {
        self.fee_rate * (parent_vsize + CHILD_VSIZE)
    }

    /// The fee in the asset for a parent of `parent_vsize`, rounded up. Capped at `u64::MAX`, more
    /// than anybody can pay, rather than wrapping around to a small fee.
    pub fn asset_fee(&self, parent_vsize: u64) -> u64 {
        let (num, den) = self.units_per_sat;
        let fee = (u128::from(self.package_sats(parent_vsize)) * u128::from(num))
            .div_ceil(u128::from(den));
        u64::try_from(fee).unwrap_or(u64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_the_package_and_rounds_up() {
        let p = Pricing {
            fee_rate: 2,
            units_per_sat: (1, 3),
            max_parent_vsize: 1_000,
        };
        assert_eq!(p.package_sats(200), 720);
        assert_eq!(p.asset_fee(200), 240);
        assert_eq!(p.asset_fee(201), 241);

        // an asset with many decimals
        let mut p = p;
        p.units_per_sat = (u64::MAX / 100, 1);
        assert_eq!(p.asset_fee(200), u64::MAX);
        p.units_per_sat = (u64::MAX, u64::MAX);
        assert_eq!(p.asset_fee(200), 720);
    }

    #[test]
    fn limits_the_parent_size() {
        let mut p = Pricing {
            fee_rate: 2,
            units_per_sat: (1, 1),
            max_parent_vsize: 1_000,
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
}
