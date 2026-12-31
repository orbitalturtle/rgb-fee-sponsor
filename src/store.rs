//! The database: quotes, the packages that pay for them and the pool's split. SQLite, in one file.
//!
//! Everything is saved before it counts: a TX that isn't in here has never been sent. Except the one
//! that takes an expired package's coin back: the package keeps that coin reserved.

use std::path::Path;

use rgb_lib::{
    bitcoin::{
        Amount, ScriptBuf, Transaction,
        consensus::encode::{deserialize_hex, serialize_hex},
    },
    wallet::Invoice,
};
use sqlx::{
    Connection, Row, SqliteConnection,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteRow, SqliteSynchronous},
};
use tokio::runtime::Runtime;

use crate::{
    Error, Quote, Topup, TransferState,
    pool::{Coin, FanOut, Split},
    sponsor::{Child, Entry, Package, Progress},
};

/// Blocks on each query, so it may not be used or dropped inside an async runtime.
pub struct Store {
    connection: SqliteConnection,
    runtime: Runtime,
}

impl Store {
    /// Open the database at `path`, or create it.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full);
        Self::connect(&options)
    }

    /// A database that is gone once it is dropped, for tests.
    pub fn in_memory() -> Result<Self, Error> {
        Self::connect(&SqliteConnectOptions::new().in_memory(true))
    }

    fn connect(options: &SqliteConnectOptions) -> Result<Self, Error> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(invalid)?;
        let connection = runtime.block_on(async {
            let mut connection = SqliteConnection::connect_with(options).await?;
            sqlx::migrate!().run(&mut connection).await?;
            Ok::<_, sqlx::Error>(connection)
        })?;
        Ok(Self {
            connection,
            runtime,
        })
    }

    /// Save a quote and its transfer, all of it or nothing.
    pub(crate) fn save(&mut self, entry: &Entry) -> Result<(), Error> {
        let quote = &entry.quote;
        let report = entry.report();
        let package = entry.package.as_ref();
        let topup_sent = entry.topup_sent.as_ref();
        let topup_coin = topup_sent.and_then(|(_, coin)| coin.as_ref());
        self.runtime.block_on(async {
            let mut db = self.connection.begin().await?;
            sqlx::query(
                "INSERT INTO quotes (quote_id, asset_id, fee_amount, invoice, max_vsize, expires_at,
                     submit_by, state, reason, finished_at, txid, child_txid, confirmations, parent,
                     coin, coin_sats, received_amount, paid_sats, fee_rate, quoted_fee_rate,
                     progress, topup_sats, topup_script, topup_tx, topup_coin, topup_coin_sats,
                     client_ref, batch_transfer_idx)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                     ?, ?, ?)
                 ON CONFLICT (quote_id) DO UPDATE SET
                     state = excluded.state, reason = excluded.reason,
                     finished_at = excluded.finished_at, txid = excluded.txid,
                     child_txid = excluded.child_txid, confirmations = excluded.confirmations,
                     parent = excluded.parent, coin = excluded.coin, coin_sats = excluded.coin_sats,
                     received_amount = excluded.received_amount, paid_sats = excluded.paid_sats,
                     fee_rate = excluded.fee_rate, progress = excluded.progress,
                     topup_tx = excluded.topup_tx, topup_coin = excluded.topup_coin,
                     topup_coin_sats = excluded.topup_coin_sats",
            )
            .bind(&quote.quote_id)
            .bind(&quote.asset_id)
            .bind(quote.fee_amount.to_string())
            .bind(quote.invoice.invoice_string())
            .bind(int(quote.max_vsize))
            .bind(int(quote.expires_at))
            .bind(int(entry.submit_by))
            .bind(state_name(&entry.state))
            .bind(report.reason)
            .bind(entry.finished_at.map(int))
            .bind(report.txid.map(|t| t.to_string()))
            .bind(report.child_txid.map(|t| t.to_string()))
            .bind(int(entry.confirmations))
            .bind(package.map(|p| serialize_hex(&p.parent)))
            .bind(package.map(|p| p.coin.outpoint.to_string()))
            .bind(package.map(|p| int(p.coin.value.to_sat())))
            .bind(entry.received_amount.map(|a| a.to_string()))
            .bind(entry.paid_sats.map(int))
            .bind(report.fee_rate.map(int))
            .bind(int(entry.quoted_fee_rate))
            .bind(entry.progress.name())
            .bind(quote.topup.as_ref().map(|t| int(t.sats)))
            .bind(quote.topup.as_ref().map(|t| t.script_pubkey.to_hex_string()))
            .bind(topup_sent.map(|(tx, _)| serialize_hex(tx)))
            .bind(topup_coin.map(|c| c.outpoint.to_string()))
            .bind(topup_coin.map(|c| int(c.value.to_sat())))
            .bind(&quote.client_ref)
            .bind(entry.batch_transfer_idx)
            .execute(&mut *db)
            .await?;
            // those of the last package stay, as a record
            if let Some(package) = package {
                sqlx::query("DELETE FROM children WHERE quote_id = ?")
                    .bind(&quote.quote_id)
                    .execute(&mut *db)
                    .await?;
                for child in &package.children {
                    sqlx::query("INSERT INTO children (quote_id, tx, fee_rate) VALUES (?, ?, ?)")
                        .bind(&quote.quote_id)
                        .bind(serialize_hex(&child.tx))
                        .bind(int(child.fee_rate))
                        .execute(&mut *db)
                        .await?;
                }
            }
            db.commit().await
        })?;
        Ok(())
    }

    /// Delete a quote that nobody has seen.
    pub(crate) fn remove(&mut self, quote_id: &str) -> Result<(), Error> {
        let query = sqlx::query("DELETE FROM quotes WHERE quote_id = ?").bind(quote_id);
        self.runtime.block_on(query.execute(&mut self.connection))?;
        Ok(())
    }

    pub(crate) fn load(&mut self) -> Result<Vec<Entry>, Error> {
        let quotes = sqlx::query("SELECT * FROM quotes");
        let rows = self
            .runtime
            .block_on(quotes.fetch_all(&mut self.connection))?;
        rows.iter().map(|row| self.entry(row)).collect()
    }

    fn entry(&mut self, row: &SqliteRow) -> Result<Entry, Error> {
        let quote = Quote {
            quote_id: row.try_get("quote_id")?,
            asset_id: row.try_get("asset_id")?,
            fee_amount: parse(row.try_get("fee_amount")?)?,
            invoice: Invoice::new(row.try_get("invoice")?)?,
            max_vsize: uint(row.try_get("max_vsize")?),
            expires_at: uint(row.try_get("expires_at")?),
            topup: match row.try_get::<Option<i64>, _>("topup_sats")? {
                Some(sats) => {
                    let script: String = row.try_get("topup_script")?;
                    let script_pubkey = ScriptBuf::from_hex(&script).map_err(invalid)?;
                    Some(Topup {
                        sats: uint(sats),
                        script_pubkey,
                    })
                }
                None => None,
            },
            client_ref: row.try_get("client_ref")?,
        };
        let package = match row.try_get::<Option<String>, _>("parent")? {
            Some(parent) => Some(Package {
                parent: transaction(&parent)?,
                coin: Coin {
                    outpoint: parse(row.try_get("coin")?)?,
                    value: Amount::from_sat(uint(row.try_get("coin_sats")?)),
                },
                children: self.children(&quote.quote_id)?,
            }),
            None => None,
        };
        let state: String = row.try_get("state")?;
        let optional = |column: &str| {
            let text = row.try_get::<Option<String>, _>(column)?;
            text.map(|t| parse(&t)).transpose()
        };
        let txid = optional("txid")?;
        let child_txid = optional("child_txid")?;
        let missing = || invalid(format!("no TX for {state} quote {}", quote.quote_id));
        let progress: &str = row.try_get("progress")?;
        let progress = Progress::from_name(progress).ok_or_else(|| invalid(progress))?;
        let transfer_state = match state.as_str() {
            "quoted" => TransferState::Quoted,
            "failed" => TransferState::Failed,
            "expired" => TransferState::Expired,
            "unpaid" => TransferState::Unpaid(row.try_get("reason")?),
            "submitted" => TransferState::Submitted {
                parent_txid: txid.ok_or_else(missing)?,
                child_txid: child_txid.ok_or_else(missing)?,
            },
            "submitted_by_others" => TransferState::SubmittedByOthers {
                parent_txid: txid.ok_or_else(missing)?,
            },
            "confirmed" => TransferState::Confirmed {
                parent_txid: txid.ok_or_else(missing)?,
                child_txid,
            },
            "settled" => TransferState::Settled {
                parent_txid: txid.ok_or_else(missing)?,
                child_txid,
            },
            _ => return Err(invalid(format!("unknown state {state}"))),
        };
        let optional_int =
            |column: &str| Ok::<_, Error>(row.try_get::<Option<i64>, _>(column)?.map(uint));
        let received_amount: Option<String> = row.try_get("received_amount")?;
        Ok(Entry {
            batch_transfer_idx: row.try_get("batch_transfer_idx")?,
            submit_by: uint(row.try_get("submit_by")?),
            state: transfer_state,
            finished_at: optional_int("finished_at")?,
            progress,
            txid,
            fee_rate: optional_int("fee_rate")?,
            quoted_fee_rate: uint(row.try_get("quoted_fee_rate")?),
            confirmations: uint(row.try_get("confirmations")?),
            package,
            received_amount: received_amount.map(|a| parse(&a)).transpose()?,
            paid_sats: optional_int("paid_sats")?,
            topup_sent: match row.try_get::<Option<String>, _>("topup_tx")? {
                Some(tx) => {
                    let coin = match row.try_get::<Option<String>, _>("topup_coin")? {
                        Some(outpoint) => Some(Coin {
                            outpoint: parse(&outpoint)?,
                            value: Amount::from_sat(uint(row.try_get("topup_coin_sats")?)),
                        }),
                        None => None,
                    };
                    Some((transaction(&tx)?, coin))
                }
                None => None,
            },
            quote,
        })
    }

    fn children(&mut self, quote_id: &str) -> Result<Vec<Child>, Error> {
        let query = sqlx::query("SELECT tx, fee_rate FROM children WHERE quote_id = ? ORDER BY id")
            .bind(quote_id);
        let rows = self
            .runtime
            .block_on(query.fetch_all(&mut self.connection))?;
        rows.iter()
            .map(|row| {
                Ok(Child {
                    tx: transaction(row.try_get("tx")?)?,
                    fee_rate: uint(row.try_get("fee_rate")?),
                })
            })
            .collect()
    }

    /// Save the pool's split, or that there is none.
    pub(crate) fn save_split(&mut self, fan_out: Option<&FanOut>) -> Result<(), Error> {
        self.runtime.block_on(async {
            let mut db = self.connection.begin().await?;
            sqlx::query("DELETE FROM splits").execute(&mut *db).await?;
            if let Some(fan_out) = fan_out {
                let inputs = fan_out.inputs.iter();
                let inputs: Vec<String> = inputs
                    .map(|c| format!("{}={}", c.outpoint, c.value.to_sat()))
                    .collect();
                for split in &fan_out.versions {
                    sqlx::query(
                        "INSERT INTO splits (txid, fee_rate, coins, inputs) VALUES (?, ?, ?, ?)",
                    )
                    .bind(split.txid.to_string())
                    .bind(int(split.fee_rate))
                    .bind(int(fan_out.coins as u64))
                    .bind(inputs.join(" "))
                    .execute(&mut *db)
                    .await?;
                }
            }
            db.commit().await
        })?;
        Ok(())
    }

    pub(crate) fn load_split(&mut self) -> Result<Option<FanOut>, Error> {
        let query = sqlx::query("SELECT * FROM splits ORDER BY rowid");
        let rows = self
            .runtime
            .block_on(query.fetch_all(&mut self.connection))?;
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        let inputs: &str = first.try_get("inputs")?;
        let coin = |input: &str| {
            let (outpoint, sats) = input.split_once('=').ok_or_else(|| invalid(input))?;
            Ok::<_, Error>(Coin {
                outpoint: parse(outpoint)?,
                value: Amount::from_sat(parse(sats)?),
            })
        };
        let versions = rows.iter().map(|row| {
            Ok::<_, Error>(Split {
                txid: parse(row.try_get("txid")?)?,
                fee_rate: uint(row.try_get("fee_rate")?),
            })
        });
        Ok(Some(FanOut {
            inputs: inputs.split(' ').map(coin).collect::<Result<_, _>>()?,
            coins: uint(first.try_get("coins")?) as usize,
            versions: versions.collect::<Result<_, _>>()?,
        }))
    }
}

/// The name of a state in the database. Not the API's, which may change and has other states.
fn state_name(state: &TransferState) -> &'static str {
    match state {
        TransferState::Quoted => "quoted",
        TransferState::Failed => "failed",
        TransferState::Expired => "expired",
        TransferState::Unpaid(_) => "unpaid",
        TransferState::Submitted { .. } => "submitted",
        TransferState::SubmittedByOthers { .. } => "submitted_by_others",
        TransferState::Confirmed { .. } => "confirmed",
        TransferState::Settled { .. } => "settled",
    }
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        Self::Store(e.to_string())
    }
}

/// What the database holds makes no sense.
fn invalid(e: impl ToString) -> Error {
    Error::Store(e.to_string())
}

fn parse<T: std::str::FromStr<Err: ToString>>(text: &str) -> Result<T, Error> {
    text.parse().map_err(|e: T::Err| invalid(e))
}

fn transaction(hex: &str) -> Result<Transaction, Error> {
    deserialize_hex(hex).map_err(invalid)
}

/// SQLite's integers are signed. None of ours come near the limit.
fn int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn uint(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}
