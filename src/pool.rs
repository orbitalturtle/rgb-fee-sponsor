//! The BTC that pays for children. PoC: one P2WPKH key; each child takes one confirmed UTXO,
//! since TRUC allows no unconfirmed ancestor besides the parent. Fan-out comes in step 2.

use std::collections::HashSet;

use rgb_lib::bitcoin::{
    Address, Amount, CompressedPublicKey, Network, OutPoint, PrivateKey,
    hashes::{Hash, sha256},
    secp256k1::{Secp256k1, SecretKey},
};

use crate::{Error, rpc::BitcoindRpc};

/// A pool UTXO reserved for one child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coin {
    pub outpoint: OutPoint,
    pub value: Amount,
}

pub struct Pool {
    pub(crate) secret: SecretKey,
    pub(crate) public: CompressedPublicKey,
    address: Address,
    reserved: HashSet<OutPoint>,
}

impl Pool {
    /// A pool whose key is derived from `seed` (PoC: the service will use the enclave signer).
    pub fn from_seed(seed: &[u8], network: Network) -> Self {
        let secret = SecretKey::from_slice(sha256::Hash::hash(seed).as_byte_array())
            .expect("a SHA-256 is a valid key");
        let public = CompressedPublicKey::from_private_key(
            &Secp256k1::new(),
            &PrivateKey::new(secret, network),
        )
        .expect("compressed");
        let address = Address::p2wpkh(&public, network);
        Self {
            secret,
            public,
            address,
            reserved: HashSet::new(),
        }
    }

    /// Where to send BTC to fund the pool.
    pub fn address(&self) -> &Address {
        &self.address
    }

    /// Reserve a confirmed UTXO of at least `min` that no other child uses.
    pub fn take(&mut self, bitcoind_rpc: &BitcoindRpc, min: Amount) -> Result<Coin, Error> {
        let mut unspents = bitcoind_rpc.confirmed_unspents(&self.address.to_string())?;
        unspents.sort_by_key(|(_, value)| *value);
        let (outpoint, value) = unspents
            .into_iter()
            .find(|(o, v)| *v >= min && !self.reserved.contains(o))
            .ok_or(Error::NoFunds(min.to_sat()))?;
        self.reserved.insert(outpoint);
        Ok(Coin { outpoint, value })
    }

    /// Give back a coin whose child was not submitted.
    pub fn release(&mut self, coin: &Coin) {
        self.reserved.remove(&coin.outpoint);
    }
}
