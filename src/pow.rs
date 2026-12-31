//! The proof of work on `quote.create`: the proxy protocol's puzzle, with the wallet's
//! `client_ref` in place of the transfer ID.

use rgb_lib::bitcoin::hashes::{Hash, sha256};

/// How far `pow_timestamp` may be from our clock, in seconds.
pub const POW_WINDOW_SECS: u64 = 300;

/// A wallet's proof of work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    pub timestamp: u64,
    /// 1 to 64 printable ASCII characters
    pub nonce: String,
}

impl Proof {
    /// The leading zero bits of SHA-256(client_ref || pow_timestamp || pow_nonce).
    pub fn zero_bits(&self, client_ref: &str) -> u32 {
        let input = format!("{client_ref}{}{}", self.timestamp, self.nonce);
        let digest = sha256::Hash::hash(input.as_bytes()).to_byte_array();
        let mut bits = 0;
        for byte in digest {
            bits += byte.leading_zeros();
            if byte != 0 {
                break;
            }
        }
        bits
    }

    /// Whether it meets `difficulty` at `now`. Any proof does at 0.
    pub fn meets(&self, client_ref: &str, difficulty: u32, now: u64) -> bool {
        difficulty == 0
            || (self.timestamp.abs_diff(now) <= POW_WINDOW_SECS
                && self.zero_bits(client_ref) >= difficulty)
    }

    /// What a wallet computes: a proof for `difficulty`, made at `timestamp`.
    pub fn solve(client_ref: &str, timestamp: u64, difficulty: u32) -> Self {
        (0u64..)
            .map(|n| Self {
                timestamp,
                nonce: n.to_string(),
            })
            .find(|p| difficulty == 0 || p.zero_bits(client_ref) >= difficulty)
            .expect("found")
    }
}

/// Whether `nonce` is 1 to 64 printable ASCII characters.
pub fn is_valid_nonce(nonce: &str) -> bool {
    (1..=64).contains(&nonce.len()) && nonce.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// The difficulty while `free` of `total` UTXO slots or pool coins are free: 0 while at least half
/// are, then rising to `max` as the last ones go.
pub fn difficulty(free: u64, total: u64, max: u32) -> u32 {
    if total == 0 || free * 2 >= total {
        return 0;
    }
    let short = total - free * 2;
    // rounded up, so that it is above 0 as soon as fewer than half are free
    (u64::from(max) * short).div_ceil(total) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const REF: &str = "5f0c2e9a41d87b36c0e4a9f1d2b7c683";

    #[test]
    fn proofs_are_checked() {
        let proof = Proof::solve(REF, 1_000, 12);
        assert!(proof.zero_bits(REF) >= 12);
        assert!(proof.meets(REF, 12, 1_000 + POW_WINDOW_SECS));
        assert!(proof.meets(REF, 12, 1_000 - POW_WINDOW_SECS));
        assert!(!proof.meets(REF, 12, 1_000 + POW_WINDOW_SECS + 1));
        // bound to client_ref
        let other = "5f0c2e9a41d87b36c0e4a9f1d2b7c684";
        let weak = (0..).find(|d| !proof.meets(other, *d, 1_000)).unwrap();
        assert!(weak <= 12);
        // at 0, anything goes
        let any = Proof {
            timestamp: 0,
            nonce: "x".to_string(),
        };
        assert!(any.meets(REF, 0, 1_000));
    }

    #[test]
    fn known_digests() {
        // as Python's hashlib computes them
        let proof = |nonce: &str| Proof {
            timestamp: 1_791_367_210,
            nonce: nonce.to_string(),
        };
        // 75e4eec8...
        assert_eq!(proof("0").zero_bits(REF), 1);
        // 0007eeb3...
        assert_eq!(proof("631").zero_bits(REF), 13);
    }

    #[test]
    fn nonces_are_checked() {
        assert!(is_valid_nonce("0"));
        assert!(is_valid_nonce(&"~".repeat(64)));
        assert!(!is_valid_nonce(""));
        assert!(!is_valid_nonce(&"a".repeat(65)));
        assert!(!is_valid_nonce("é"));
        assert!(!is_valid_nonce("\n"));
    }

    #[test]
    fn difficulty_rises_as_slots_run_low() {
        assert_eq!(difficulty(10, 20, 24), 0);
        assert_eq!(difficulty(20, 20, 24), 0);
        assert_eq!(difficulty(9, 20, 24), 3);
        assert_eq!(difficulty(5, 20, 24), 12);
        assert_eq!(difficulty(0, 20, 24), 24);
        assert_eq!(difficulty(0, 0, 24), 0);
        assert_eq!(difficulty(0, 20, 0), 0);
    }
}
