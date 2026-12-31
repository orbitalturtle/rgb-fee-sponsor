//! Fee Sponsor: pays the Bitcoin fee of zero-fee RGB sends and is paid back in the asset, inside
//! the same transaction.
//!
//! The sender's wallet adds the Fee Sponsor as a second recipient and sends with `fee_rate = 0`
//! (a version 3 parent with a P2A output, see RGB-Tools/rgb-lib#136). Once every recipient has
//! ACKed, the proxy releases the parent; the Fee Sponsor checks it, then submits it with a child
//! that spends the P2A output and pays for both.

pub mod api;
pub mod child;
pub mod client;
pub mod error;
pub mod fee_wallet;
pub mod pool;
pub mod pow;
pub mod pricing;
pub mod rpc;
pub mod service;
pub mod sponsor;
pub mod store;
pub mod validator;

pub use error::Error;
pub use service::Service;
pub use sponsor::{
    MAX_RETENTION_GRACE_SECS, MIN_RETENTION_GRACE_SECS, Quote, QuoteRequest, Report,
    SUBMIT_WINDOW_SECS, Sponsor, Topup, TopupRequest, TransferState, coin_value,
};
pub use store::Store;
