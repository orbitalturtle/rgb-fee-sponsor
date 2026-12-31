-- One row per quote, kept for good. Asset amounts are text, since they can exceed SQLite's integers.
CREATE TABLE quotes (
    quote_id        TEXT    PRIMARY KEY,
    asset_id        TEXT    NOT NULL,
    fee_amount      TEXT    NOT NULL,
    invoice         TEXT    NOT NULL,
    max_vsize       INTEGER NOT NULL,
    expires_at      INTEGER NOT NULL,
    submit_by       INTEGER NOT NULL,

    -- 'quoted', 'failed', 'expired', 'unpaid', 'submitted', 'submitted_by_others', 'confirmed' or
    -- 'settled'
    state           TEXT    NOT NULL,
    -- how far the payment got, since the state doesn't tell: 'quoted', 'received', 'acked',
    -- 'released', 'cancelled' or 'dropped'
    progress        TEXT    NOT NULL,
    reason          TEXT,
    finished_at     INTEGER,
    txid            TEXT,
    child_txid      TEXT,
    confirmations   INTEGER NOT NULL,

    -- the package we pay for, while it isn't confirmed
    parent          TEXT,
    coin            TEXT,
    coin_sats       INTEGER,

    -- what we got and what it cost
    received_amount TEXT,
    paid_sats       INTEGER,
    fee_rate        INTEGER,
    -- sat/vB the quote was priced at: its child gets a coin that can pay at least this
    quoted_fee_rate INTEGER NOT NULL,

    -- the wallet's reference for the transfer: a repeat of the request with it gets the same quote
    client_ref      TEXT,
    -- where the RGB wallet keeps the transfer
    batch_transfer_idx INTEGER NOT NULL,

    -- the top-up the quote includes, if any: sats, and the sender's script as hex
    topup_sats      INTEGER,
    topup_script    TEXT,
    -- the TX that sends it on its own, when somebody else's child got the parent mined, and the
    -- coin it spends while that coin stays reserved (until the TX confirms)
    topup_tx        TEXT,
    topup_coin      TEXT,
    topup_coin_sats INTEGER
) STRICT;

-- The children built for a package, oldest first. Each replaces the one before, but any of them can
-- be the one that confirms.
CREATE TABLE children (
    id       INTEGER PRIMARY KEY,
    quote_id TEXT    NOT NULL REFERENCES quotes (quote_id) ON DELETE CASCADE,
    tx       TEXT    NOT NULL,
    fee_rate INTEGER NOT NULL
) STRICT;

CREATE INDEX children_quote_id ON children (quote_id);

-- The versions of the pool split that waits for a block. They spend the same coins.
CREATE TABLE splits (
    txid     TEXT    PRIMARY KEY,
    fee_rate INTEGER NOT NULL,
    coins    INTEGER NOT NULL,
    -- 'txid:vout=sats', separated by spaces
    inputs   TEXT    NOT NULL
) STRICT;
