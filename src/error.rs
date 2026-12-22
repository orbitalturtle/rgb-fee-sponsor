/// Errors of the Fee Sponsor.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("rgb-lib: {0}")]
    Rgb(#[from] rgb_lib::Error),
    #[error("bitcoind RPC: {0}")]
    Rpc(String),
    #[error("package refused: {0}")]
    Refused(String),
    #[error("no confirmed funding UTXO of at least {0} sats")]
    NoFunds(u64),
    #[error("asset {0} is not accepted")]
    AssetNotAccepted(String),
    #[error("parent of {vsize} vB above the limit of {max} vB")]
    ParentTooLarge { vsize: u64, max: u64 },
    #[error("market fee rate of {fee_rate} sat/vB above the limit of {max}")]
    FeeRateTooHigh { fee_rate: u64, max: u64 },
    #[error("unknown quote {0}")]
    UnknownQuote(String),
    #[error("the quote's {0} does not match its invoice")]
    QuoteMismatch(&'static str),
    #[error("database: {0}")]
    Store(String),
    #[error("invalid top-up {field}: {reason}")]
    InvalidTopup { field: &'static str, reason: String },
    #[error("proof of work below difficulty {difficulty}, or out of time")]
    InvalidPow { difficulty: u32 },
    #[error("client_ref already used for another request")]
    ClientRefMismatch,
    #[error("quote {0} has a payment, so it can't be cancelled")]
    QuoteInUse(String),
    #[error("child: {0}")]
    Child(String),
    #[error("accepted a payment to invoice {0:?}, which has no quote")]
    PaidWithoutQuote(Option<String>),
}
