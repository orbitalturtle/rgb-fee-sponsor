//! End-to-end on regtest: a sender's wallet, a recipient and the Fee Sponsor. Start the stack
//! with `./regtest.sh start` first.

use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, sleep},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rgb_fee_sponsor::{
    Error, Quote, QuoteRequest, SUBMIT_WINDOW_SECS, Service, Sponsor, Store, TopupRequest,
    TransferState, api,
    child::build_child,
    client::{estimate_parent_vsize, sponsor_recipient},
    coin_value,
    fee_wallet::FeeWallet,
    pool::{Coin, Pool, Target},
    pow::Proof,
    pricing::{Pricing, package_sats},
    rpc::BitcoindRpc,
    service::Config,
};
use rgb_lib::{
    AssetSchema, Assignment, BitcoinNetwork, Encryption, ReceiveAmountPolicy, TransferStatus,
    bitcoin::{
        Address, Amount, Network, OutPoint, Psbt, ScriptBuf, Transaction, TxOut, Txid, Witness,
        consensus::encode::{deserialize_hex, serialize_hex},
        transaction::Version,
    },
    keys::{Keys, WitnessVersion, generate_keys},
    wallet::{
        AssetFilter, DatabaseType, IndexerConfig, Invoice, Online, OnlineOptions, ReceiveData,
        Recipient, RgbWalletOpsOffline, RgbWalletOpsOnline, SinglesigKeys, Transfer, TransferScope,
        Wallet, WalletData, WitnessData,
    },
};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use tempfile::TempDir;

const BITCOIND: &str = "http://127.0.0.1:28443";
const ELECTRUM: &str = "tcp://127.0.0.1:60001";
const PROXY: &str = "rpc://127.0.0.1:3100/json-rpc";
const ISSUED: u64 = 10_000;
const TO_BOB: u64 = 1_000;
const PRICING: Pricing = Pricing {
    fee_rate: 2,
    max_fee_rate: 20,
    units_per_sat: (1, 1),
    max_parent_vsize: 1_000,
    max_topup_sats: 10_000,
};

const TARGET: Target = Target {
    coins: 4,
    coin_value: Amount::from_sat(10_000),
};

// the tests share one chain: one at a time
static CHAIN: Mutex<()> = Mutex::new(());

fn node() -> BitcoindRpc {
    BitcoindRpc::new(BITCOIND, "user", "default_password")
}

fn miner() -> BitcoindRpc {
    BitcoindRpc::new(
        &format!("{BITCOIND}/wallet/miner"),
        "user",
        "default_password",
    )
}

fn mine(blocks: u64) {
    let address = miner().call("getnewaddress", json!([])).unwrap();
    miner()
        .call("generatetoaddress", json!([blocks, address]))
        .unwrap();
}

/// Mine a block with just `tx`, whether or not the mempool would take it.
fn mine_tx(tx: &str) {
    let address = miner().call("getnewaddress", json!([])).unwrap();
    miner()
        .call("generateblock", json!([address, [tx]]))
        .unwrap();
}

fn send_btc(address: &str, btc: f64) {
    miner()
        .call("sendtoaddress", json!([address, btc]))
        .unwrap();
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "timed out: {what}"
        );
        sleep(Duration::from_millis(500));
    }
}

/// The wallet in `dir`, which is created if needed.
fn open_wallet(dir: &TempDir, keys: &Keys) -> (Wallet, Online) {
    let data = WalletData {
        data_dir: dir.path().to_string_lossy().into_owned(),
        bitcoin_network: BitcoinNetwork::Regtest,
        database_type: DatabaseType::Sqlite,
        max_allocations_per_utxo: 5,
        supported_schemas: vec![AssetSchema::Nia],
        allow_reckless_schemas: false,
        address_reuse_vanilla: false,
        address_reuse_colored_auto: false,
    };
    let mut wallet = Wallet::new(data, SinglesigKeys::from_keys(keys, None)).unwrap();
    let online = wallet
        .go_online(OnlineOptions {
            indexer_config: IndexerConfig::Electrum {
                url: ELECTRUM.to_string(),
            },
            skip_consistency_check: false,
            vanilla_sync_lookback: 20,
            failed_witness_receive_grace_secs: 0,
            proxy_auth_keys: HashMap::new(),
            evm_chains: HashMap::new(),
        })
        .unwrap();
    (wallet, online)
}

struct Party {
    dir: TempDir,
    keys: Keys,
    wallet: Wallet,
    online: Online,
    /// the proxy it sends through
    proxy: String,
    /// how long its recipients have to accept a transfer
    expiry_secs: u64,
}

impl Party {
    /// A wallet with BTC and free UTXOs, all confirmed.
    fn funded() -> Self {
        let dir = TempDir::new().unwrap();
        let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
        let (mut wallet, online) = open_wallet(&dir, &keys);
        send_btc(&wallet.get_address().unwrap(), 1.0);
        mine(1);
        // electrs needs a moment to see the block
        wait_for("UTXOs created", || {
            wallet
                .create_utxos(online, false, Some(5), None, 2, false)
                .is_ok()
        });
        mine(1);
        let mut party = Self {
            dir,
            keys,
            wallet,
            online,
            proxy: PROXY.to_string(),
            expiry_secs: 3_600,
        };
        party.wait_confirmed_utxos();
        party
    }

    fn wait_confirmed_utxos(&mut self) {
        wait_for("UTXOs confirmed", || {
            self.wallet
                .refresh(self.online, None, vec![], false)
                .is_ok()
                && self
                    .wallet
                    .list_unspents(Some(self.online), false, false)
                    .unwrap()
                    .iter()
                    .filter(|u| u.utxo.colorable)
                    .all(|u| u.utxo.exists)
        });
    }

    fn refresh(&mut self) {
        let _ = self.wallet.refresh(self.online, None, vec![], false);
    }

    fn send_begin(&mut self, asset_id: &str, recipients: Vec<Recipient>, dry_run: bool) -> String {
        self.begin(HashMap::from([(asset_id.to_string(), recipients)]), dry_run)
    }

    /// Like `send_begin`, with recipients by asset.
    fn begin(&mut self, recipients: HashMap<String, Vec<Recipient>>, dry_run: bool) -> String {
        self.wallet
            .send_begin(
                self.online,
                recipients,
                false,
                0,
                1,
                now() + self.expiry_secs,
                Some(self.proxy.clone()),
                dry_run,
            )
            .unwrap()
            .psbt
    }

    /// The zero-fee send: sign and post the consignment; nobody but the Fee Sponsor broadcasts.
    fn send(&mut self, asset_id: &str, recipients: Vec<Recipient>) -> Txid {
        let psbt = self.send_begin(asset_id, recipients, false);
        self.sign_and_post(psbt)
    }

    fn sign_and_post(&mut self, psbt: String) -> Txid {
        let signed = self.wallet.sign_psbt(psbt, None).unwrap();
        self.wallet
            .send_end(self.online, signed)
            .unwrap()
            .txid
            .parse()
            .unwrap()
    }

    fn balance(&self, asset_id: &str) -> u64 {
        self.wallet
            .get_asset_balance(asset_id.to_string())
            .unwrap()
            .settled
    }

    fn sender_status(&self, txid: &Txid) -> TransferStatus {
        self.wallet
            .list_transfers(
                AssetFilter::AnyOrNone,
                TransferScope::Txid(txid.to_string()),
            )
            .unwrap()
            .first()
            .unwrap()
            .status
    }
}

/// The transfer that pays the invoice `recipient_id`.
fn transfer(wallet: &FeeWallet, recipient_id: &str) -> Transfer {
    wallet
        .wallet()
        .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
        .unwrap()
        .into_iter()
        .find(|t| t.recipient_id.as_deref() == Some(recipient_id))
        .unwrap()
}

fn dry_run_vsize(p: &mut Party, asset_id: &str, recipients: Vec<Recipient>) -> u64 {
    estimate_parent_vsize(&Psbt::from_str(&p.send_begin(asset_id, recipients, true)).unwrap())
}

fn blind_recipient(data: &ReceiveData, amount: u64) -> Recipient {
    Recipient {
        recipient_id: data.recipient_id.clone(),
        witness_data: None,
        assignment: Assignment::Fungible(amount),
        transport_endpoints: vec![PROXY.to_string()],
        public_key: Some(data.public_key.clone()),
        encryption: Encryption::Optional,
        expiration_timestamp: Some(data.expiration_timestamp),
    }
}

struct World {
    sender: Party,
    bob: Party,
    bob_invoice: ReceiveData,
    sponsor: Sponsor,
    asset_id: String,
    /// what a restart of the Fee Sponsor needs
    start: Start,
}

/// The Fee Sponsor's files, keys and settings.
struct Start {
    dir: TempDir,
    keys: Keys,
    contract: String,
    quote_ttl_secs: u64,
    submit_window_secs: u64,
}

impl Start {
    fn database(&self) -> PathBuf {
        self.dir.path().join("fee-sponsor.db")
    }

    fn sponsor(&self, asset_id: &str, wallet: (Wallet, Online), node: BitcoindRpc) -> Sponsor {
        let pool = Pool::from_seed(self.pool_seed().as_bytes(), Network::Regtest, TARGET);
        let mut sponsor = Sponsor::new(
            PRICING,
            self.quote_ttl_secs,
            self.submit_window_secs,
            FeeWallet::new(wallet.0, wallet.1, vec![PROXY.to_string()]),
            pool,
            node,
            Store::open(&self.database()).unwrap(),
        )
        .unwrap();
        // onboarding an accepted asset: imports its contract once
        let wallet = sponsor.wallet();
        wallet.accept_asset(asset_id, &self.contract).unwrap();
        sponsor
    }

    fn pool_seed(&self) -> String {
        self.dir.path().to_string_lossy().into_owned()
    }

    /// What the database says each transfer's child paid.
    fn paid_sats(&self) -> Vec<Option<String>> {
        self.sql("SELECT CAST(paid_sats AS TEXT) FROM quotes")
    }

    /// Run a statement on the database, next to the Fee Sponsor. Returns the first column.
    fn sql(&self, statement: &'static str) -> Vec<Option<String>> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let options = SqliteConnectOptions::new().filename(self.database());
            let mut db = SqliteConnection::connect_with(&options).await.unwrap();
            let rows = sqlx::query_scalar(statement).fetch_all(&mut db).await;
            db.close().await.unwrap();
            rows.unwrap()
        })
    }
}

fn world() -> World {
    world_on(node())
}

fn world_on(sponsor_node: BitcoindRpc) -> World {
    let mut w = world_with_empty_pool(sponsor_node);
    for _ in 0..3 {
        send_btc(&w.sponsor.pool().address().to_string(), 0.001);
    }
    mine(1);
    w
}

fn world_with_empty_pool(sponsor_node: BitcoindRpc) -> World {
    world_with_times(sponsor_node, 7_200, SUBMIT_WINDOW_SECS)
}

fn world_with_times(
    sponsor_node: BitcoindRpc,
    quote_ttl_secs: u64,
    submit_window_secs: u64,
) -> World {
    let sender = Party::funded();
    let asset_id = sender
        .wallet
        .issue_asset_nia("USDT".into(), "Tether".into(), 0, vec![ISSUED])
        .unwrap()
        .asset_id;
    let mut bob = Party::funded();
    let bob_invoice = bob
        .wallet
        .blind_receive(
            Some(bob.online),
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            now() + 86_400,
            vec![PROXY.to_string()],
            1,
            None,
            None,
        )
        .unwrap();

    let fee_party = Party::funded();
    let contracts = fee_party.dir.path().to_string_lossy().into_owned();
    let contract = sender.wallet.export_contract(asset_id.clone(), contracts);
    let start = Start {
        dir: fee_party.dir,
        keys: fee_party.keys,
        contract: contract.unwrap(),
        quote_ttl_secs,
        submit_window_secs,
    };
    let wallet = (fee_party.wallet, fee_party.online);
    let sponsor = start.sponsor(&asset_id, wallet, sponsor_node);
    World {
        sender,
        bob,
        bob_invoice,
        sponsor,
        asset_id,
        start,
    }
}

impl World {
    /// Stop the Fee Sponsor wherever it is and start it again, on `node`.
    fn restart(mut self, node: BitcoindRpc) -> Self {
        // the wallet's files are locked while it is in use
        drop(self.sponsor);
        let wallet = open_wallet(&self.start.dir, &self.start.keys);
        self.sponsor = self.start.sponsor(&self.asset_id, wallet, node);
        self
    }

    /// Quote and send a sponsored transfer to Bob's first invoice.
    fn sponsored_send(&mut self) -> (Quote, Txid) {
        self.sponsored_send_topped_up(None)
    }

    /// Like `sponsored_send`, with a quote for `topup`.
    fn sponsored_send_topped_up(&mut self, topup: Option<&TopupRequest>) -> (Quote, Txid) {
        let to_bob = blind_recipient(&self.bob_invoice, TO_BOB);
        let vsize = dry_run_vsize(&mut self.sender, &self.asset_id, vec![to_bob.clone()]);
        let quote = self
            .sponsor
            .quote_topup(&self.asset_id, vsize, topup)
            .unwrap();
        let txid = self.sender.send(
            &self.asset_id,
            vec![to_bob, sponsor_recipient(&quote).unwrap()],
        );
        (quote, txid)
    }

    /// Like `sponsored_send`, but returns a TX of the sender's that spends the same input
    /// elsewhere, as hex.
    fn sponsored_send_with_conflict(&mut self) -> (Quote, String) {
        let to_bob = blind_recipient(&self.bob_invoice, TO_BOB);
        let vsize = dry_run_vsize(&mut self.sender, &self.asset_id, vec![to_bob.clone()]);
        let quote = self.sponsor.quote(&self.asset_id, vsize).unwrap();
        let recipients = vec![to_bob, sponsor_recipient(&quote).unwrap()];
        let sender = &mut self.sender;
        let psbt = sender.send_begin(&self.asset_id, recipients, false);

        let mut conflict = Psbt::from_str(&psbt).unwrap();
        let script_pubkey = self.sponsor.pool().address().script_pubkey();
        conflict.unsigned_tx.version = Version::TWO;
        conflict.unsigned_tx.output = vec![TxOut {
            value: Amount::from_sat(500),
            script_pubkey,
        }];
        conflict.outputs = vec![Default::default()];
        let signed = sender.wallet.sign_psbt(conflict.to_string(), None).unwrap();
        let conflict = Psbt::from_str(&signed).unwrap().extract_tx().unwrap();

        let signed = sender.wallet.sign_psbt(psbt, None).unwrap();
        sender.wallet.send_end(sender.online, signed).unwrap();
        (quote, serialize_hex(&conflict))
    }

    /// Another sender, with an asset of its own that the Fee Sponsor accepts.
    fn add_sender(&mut self) -> (Party, String) {
        let sender = Party::funded();
        let asset_id = sender
            .wallet
            .issue_asset_nia("OTHER".into(), "Other".into(), 0, vec![ISSUED])
            .unwrap()
            .asset_id;
        let contracts = TempDir::new().unwrap();
        let contract = sender
            .wallet
            .export_contract(
                asset_id.clone(),
                contracts.path().to_string_lossy().into_owned(),
            )
            .unwrap();
        self.sponsor
            .wallet()
            .accept_asset(&asset_id, &contract)
            .unwrap();
        (sender, asset_id)
    }

    /// Reserve every coin of the pool, so that it has no funds left.
    fn drain_pool(&mut self) -> Vec<Coin> {
        let pool = self.sponsor.pool();
        std::iter::from_fn(
            || match pool.take(&node(), Amount::ONE_SAT, Amount::ONE_SAT) {
                Ok(coin) => Some(coin),
                Err(Error::NoFunds(_)) => None,
                Err(e) => panic!("{e}"),
            },
        )
        .collect()
    }
}

/// The fee of a TX in the mempool.
fn mempool_fee(txid: &Txid) -> Amount {
    let entry = node().call("getmempoolentry", json!([txid.to_string()]));
    Amount::from_btc(entry.unwrap()["fees"]["base"].as_f64().unwrap()).unwrap()
}

/// Run the Fee Sponsor and the recipient until the quote reaches a state `done` accepts.
fn run_until(w: &mut World, quote: &Quote, done: impl Fn(&TransferState) -> bool) -> TransferState {
    wait_for("sponsor state", || {
        w.bob.refresh();
        w.sponsor.tick().unwrap();
        done(w.sponsor.status(&quote.quote_id).unwrap())
    });
    w.sponsor.status(&quote.quote_id).unwrap().clone()
}

fn assert_kept_over_a_restart(w: World, quote: &Quote, state: &str) -> World {
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert_eq!(report.state, state);
    let mut w = w.restart(node());
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(w.sponsor.report(&quote.quote_id).unwrap(), report);
    w
}

/// A top-up of 3,000 sats to one of the sender's colored scripts, where rgb-lib finds it, and that
/// script.
fn topup_request(p: &mut Party) -> (TopupRequest, ScriptBuf) {
    let coin = p
        .wallet
        .list_unspents(Some(p.online), false, false)
        .unwrap()
        .into_iter()
        .find(|u| u.utxo.colorable && u.utxo.exists)
        .unwrap()
        .utxo
        .outpoint;
    let out = node()
        .call("gettxout", json!([coin.txid, coin.vout, true]))
        .unwrap();
    let script = ScriptBuf::from_hex(out["scriptPubKey"]["hex"].as_str().unwrap()).unwrap();
    let address = Address::from_script(&script, Network::Regtest).unwrap();
    let topup = TopupRequest {
        sats: 3_000,
        address: address.to_string(),
    };
    (topup, script)
}

fn get_tx(txid: &Txid) -> Transaction {
    let hex = node()
        .call("getrawtransaction", json!([txid.to_string()]))
        .unwrap();
    deserialize_hex(hex.as_str().unwrap()).unwrap()
}

/// Whether the sender has a colored coin of `sats` that it can spend.
fn has_colored_coin(p: &mut Party, sats: u64) -> bool {
    p.refresh();
    let unspents = p.wallet.list_unspents(Some(p.online), false, false);
    unspents
        .unwrap()
        .iter()
        .any(|u| u.utxo.colorable && u.utxo.exists && u.utxo.btc_amount == sats)
}

fn in_mempool(txid: &Txid) -> bool {
    node()
        .call("getmempoolentry", json!([txid.to_string()]))
        .is_ok()
}

#[test]
fn sponsored_send_settles() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);

    // wallet: size the parent, get a quote, check it still fits with the Fee Sponsor added
    let estimate = dry_run_vsize(&mut w.sender, &w.asset_id, vec![to_bob.clone()]);
    let quote = w.sponsor.quote(&w.asset_id, estimate).unwrap();
    let recipients = vec![to_bob, sponsor_recipient(&quote).unwrap()];
    assert!(dry_run_vsize(&mut w.sender, &w.asset_id, recipients.clone()) <= quote.max_vsize);
    let txid = w.sender.send(&w.asset_id, recipients);

    // the Fee Sponsor ACKs, gets the released parent, checks it and submits the package
    let state = run_until(&mut w, &quote, |s| !matches!(s, TransferState::Quoted));
    let TransferState::Submitted {
        parent_txid,
        child_txid,
    } = state
    else {
        panic!("not submitted: {state:?}");
    };
    assert_eq!(parent_txid, txid);
    assert!(in_mempool(&parent_txid) && in_mempool(&child_txid));

    mine(1);
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Confirmed { .. })
    });
    mine(1);
    wait_for("everybody settles", || {
        w.sender.refresh();
        w.bob.refresh();
        w.sponsor.tick().unwrap();
        matches!(
            w.sponsor.status(&quote.quote_id).unwrap(),
            TransferState::Settled { .. }
        ) && w.sender.sender_status(&txid) == TransferStatus::Settled
            && w.bob.balance(&w.asset_id) == TO_BOB
    });
    let block_of = |t: &Txid| {
        node()
            .call("getrawtransaction", json!([t.to_string(), true]))
            .unwrap()["blockhash"]
            .clone()
    };
    assert_eq!(block_of(&parent_txid), block_of(&child_txid));
    assert_eq!(
        w.sponsor
            .wallet()
            .wallet()
            .get_asset_balance(w.asset_id.clone())
            .unwrap()
            .settled,
        quote.fee_amount
    );
    assert_eq!(
        w.sender.balance(&w.asset_id),
        ISSUED - TO_BOB - quote.fee_amount
    );
}

#[test]
fn fee_can_be_paid_in_another_asset() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    // the Fee Sponsor doesn't accept this one
    let sent = w
        .sender
        .wallet
        .issue_asset_nia("SENT".into(), "Sent".into(), 0, vec![ISSUED])
        .unwrap()
        .asset_id;
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);
    let begin = |w: &mut World, fee: Recipient, dry_run| {
        let recipients = HashMap::from([
            (sent.clone(), vec![to_bob.clone()]),
            (w.asset_id.clone(), vec![fee]),
        ]);
        w.sender.begin(recipients, dry_run)
    };
    // sized with a placeholder for the Fee Sponsor, since its asset may add an input
    let unused = w.bob.wallet.blind_receive(
        Some(w.bob.online),
        None,
        Assignment::Any,
        ReceiveAmountPolicy::Whatever,
        now() + 86_400,
        vec![PROXY.to_string()],
        1,
        None,
        None,
    );
    let placeholder = blind_recipient(&unused.unwrap(), 1);
    let sized = begin(&mut w, placeholder, true);
    let vsize = estimate_parent_vsize(&Psbt::from_str(&sized).unwrap());
    let quote = w.sponsor.quote(&w.asset_id, vsize).unwrap();
    let psbt = begin(&mut w, sponsor_recipient(&quote).unwrap(), false);
    let txid = w.sender.sign_and_post(psbt);

    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    mine(1);
    wait_for("everybody settles", || {
        w.sender.refresh();
        w.bob.refresh();
        w.sponsor.tick().unwrap();
        w.sponsor.report(&quote.quote_id).unwrap().state == "settled"
            && w.sender.sender_status(&txid) == TransferStatus::Settled
            && w.bob.balance(&sent) == TO_BOB
    });
    assert_eq!(w.sender.balance(&sent), ISSUED - TO_BOB);
    assert_eq!(w.sender.balance(&w.asset_id), ISSUED - quote.fee_amount);
}

#[test]
fn underpaid_send_is_nacked() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let quote = w.sponsor.quote(&w.asset_id, 300).unwrap();
    let mut underpaid = sponsor_recipient(&quote).unwrap();
    underpaid.assignment = Assignment::Fungible(quote.fee_amount - 1);
    let txid = w.sender.send(
        &w.asset_id,
        vec![blind_recipient(&w.bob_invoice, TO_BOB), underpaid],
    );

    run_until(&mut w, &quote, |s| *s == TransferState::Failed);
    // the sender fails the transfer on the NACK and gets its asset back; nothing was broadcast
    wait_for("sender fails", || {
        w.sender.refresh();
        w.sender.sender_status(&txid) == TransferStatus::Failed
    });
    assert_eq!(w.sender.balance(&w.asset_id), ISSUED);
    assert!(!in_mempool(&txid));
    let mut w = assert_kept_over_a_restart(w, &quote, "nacked");

    // finished transfers are kept for a while
    let known = |w: &World| w.sponsor.report(&quote.quote_id).is_some();
    w.sponsor.forget_finished(3_600);
    assert!(known(&w));
    w.sponsor.forget_finished(0);
    assert!(!known(&w));
}

#[test]
#[ignore = "takes over 5 minutes, the shortest expiry that rgb-lib allows"]
fn transfer_that_another_recipient_refused_was_not_released() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let quote = w.sponsor.quote(&w.asset_id, 300).unwrap();
    let picky = w
        .bob
        .wallet
        .blind_receive(
            Some(w.bob.online),
            None,
            Assignment::Fungible(TO_BOB),
            ReceiveAmountPolicy::AtLeast,
            now() + 86_400,
            vec![PROXY.to_string()],
            1,
            None,
            None,
        )
        .unwrap();
    let too_little = blind_recipient(&picky, TO_BOB - 1);
    w.sender.expiry_secs = 310;
    let sent_at = now();
    w.sender.send(
        &w.asset_id,
        vec![too_little, sponsor_recipient(&quote).unwrap()],
    );
    wait_for("accepted by us only", || {
        w.sponsor.tick().unwrap();
        w.sponsor.report(&quote.quote_id).unwrap().state == "acked"
    });
    let acked = w.sponsor.report(&quote.quote_id).unwrap();
    assert!(!acked.released && acked.reason.is_none());
    // we only learn of the refusal once the operation expires
    while now() <= sent_at + 310 {
        sleep(Duration::from_secs(1));
    }
    run_until(&mut w, &quote, |s| *s == TransferState::Failed);
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert!(!report.released);
    assert!(report.reason.unwrap().starts_with("another recipient"));
    assert_kept_over_a_restart(w, &quote, "expired");
}

#[test]
fn larger_parent_than_quoted_is_not_paid() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);
    let estimate = dry_run_vsize(&mut w.sender, &w.asset_id, vec![to_bob.clone()]);
    // a wallet that skips its size check: the quote is for a smaller parent than it sends
    let quote = w.sponsor.quote(&w.asset_id, estimate - 60).unwrap();
    let txid = w.sender.send(
        &w.asset_id,
        vec![to_bob, sponsor_recipient(&quote).unwrap()],
    );

    let state = run_until(&mut w, &quote, |s| !matches!(s, TransferState::Quoted));
    let TransferState::Unpaid(reason) = state else {
        panic!("paid: {state:?}");
    };
    assert!(reason.contains("above the quoted"), "{reason}");
    assert!(!in_mempool(&txid));
    assert_kept_over_a_restart(w, &quote, "unpaid");
}

#[test]
fn quote_for_an_unaccepted_asset_fails() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let other = w
        .sender
        .wallet
        .issue_asset_nia("OTHER".into(), "Other".into(), 0, vec![1])
        .unwrap()
        .asset_id;
    assert!(matches!(
        w.sponsor.quote(&other, 300),
        Err(Error::AssetNotAccepted(_))
    ));
}

#[test]
fn asset_can_be_accepted_again_after_a_restart() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_string_lossy().into_owned();
    let sender = &w.sender.wallet;
    let contract = sender.export_contract(w.asset_id.clone(), path).unwrap();
    // the wallet knows it already
    let wallet = w.sponsor.wallet();
    wallet.accept_asset(&w.asset_id, &contract).unwrap();
    assert_eq!(wallet.assets(), [w.asset_id.clone()]);
    // a contract of another asset than named
    let other = w.asset_id.replace("rgb:", "rgb:x");
    assert!(wallet.accept_asset(&other, &contract).is_err());
    assert_eq!(wallet.assets().len(), 1);
}

#[test]
fn cancelled_quote_frees_its_slot() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let mut quotes = vec![];
    while let Ok(quote) = w.sponsor.quote(&w.asset_id, 300) {
        quotes.push(quote);
    }
    let id = &quotes[0].quote_id;
    w.sponsor.cancel(id).unwrap();
    // again, it does nothing
    w.sponsor.cancel(id).unwrap();
    let report = w.sponsor.report(id).unwrap();
    assert_eq!(report.state, "expired");
    assert_eq!(report.reason.as_deref(), Some("cancelled"));
    let mut w = assert_kept_over_a_restart(w, &quotes[0], "expired");
    w.sponsor.quote(&w.asset_id, 300).unwrap();
    assert!(w.sponsor.quote(&w.asset_id, 300).is_err());
    assert!(matches!(
        w.sponsor.cancel("unknown"),
        Err(Error::UnknownQuote(_))
    ));
}

#[test]
fn paid_quote_cannot_be_cancelled() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let (quote, _) = w.sponsored_send();
    run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    assert!(matches!(
        w.sponsor.cancel(&quote.quote_id),
        Err(Error::QuoteInUse(_))
    ));
}

#[test]
fn repeated_client_ref_gets_the_same_quote() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let request = QuoteRequest {
        asset_id: w.asset_id.clone(),
        vsize: 300,
        topup: None,
        client_ref: Some("0123456789abcdef0123456789abcdef".to_string()),
    };
    assert!(w.sponsor.repeated(&request).unwrap().is_none());
    let quote = w.sponsor.quote_request(&request).unwrap();
    assert_eq!(
        w.sponsor.repeated(&request).unwrap().unwrap().quote_id,
        quote.quote_id
    );
    let other = QuoteRequest {
        vsize: 301,
        ..request.clone()
    };
    assert!(matches!(
        w.sponsor.repeated(&other),
        Err(Error::ClientRefMismatch)
    ));
    // kept over a restart
    let mut w = assert_kept_over_a_restart(w, &quote, "quoted");
    assert_eq!(
        w.sponsor.repeated(&request).unwrap().unwrap().quote_id,
        quote.quote_id
    );
    // a cancelled quote isn't given back
    w.sponsor.cancel(&quote.quote_id).unwrap();
    assert!(w.sponsor.repeated(&request).unwrap().is_none());
}

#[test]
fn withdrawn_quote_frees_its_slot() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let mut quotes = vec![];
    while let Ok(quote) = w.sponsor.quote(&w.asset_id, 300) {
        quotes.push(quote);
    }
    w.sponsor.withdraw(&quotes[0]).unwrap();
    assert!(w.sponsor.report(&quotes[0].quote_id).is_none());
    w.sponsor.quote(&w.asset_id, 300).unwrap();
    assert!(w.sponsor.quote(&w.asset_id, 300).is_err());
}

#[test]
fn quote_that_disagrees_with_its_invoice_is_refused() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let quote = w.sponsor.quote(&w.asset_id, 300).unwrap();
    let mismatch = |change: fn(&mut Quote)| {
        let mut quote = quote.clone();
        change(&mut quote);
        match sponsor_recipient(&quote) {
            Err(Error::QuoteMismatch(field)) => field,
            res => panic!("accepted: {res:?}"),
        }
    };
    assert_eq!(mismatch(|q| q.quote_id.push('x')), "ID");
    assert_eq!(mismatch(|q| q.asset_id.push('x')), "asset");
    // shows less than the invoice charges
    assert_eq!(mismatch(|q| q.fee_amount -= 1), "amount");
    assert_eq!(mismatch(|q| q.expires_at += 1), "expiry");
}

#[test]
fn oversized_quote_request_issues_no_invoice() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let invoices = |w: &mut World| {
        w.sponsor
            .wallet()
            .wallet()
            .list_transfers(AssetFilter::AnyOrNone, TransferScope::All)
            .unwrap()
            .len()
    };
    let max = PRICING.max_parent_vsize;
    assert!(matches!(
        w.sponsor.quote(&w.asset_id, max + 1),
        Err(Error::ParentTooLarge { .. })
    ));
    assert_eq!(invoices(&mut w), 0);
    // at the limit the quote goes through and takes an invoice
    w.sponsor.quote(&w.asset_id, max).unwrap();
    assert_eq!(invoices(&mut w), 1);
}

#[test]
fn stuck_quote_does_not_hold_up_others() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let pool_address = w.sponsor.pool().address().to_string();

    // a second sender, whose parent is larger: it has one more output
    let (mut other, other_asset) = w.add_sender();
    let to_new_output = w
        .bob
        .wallet
        .witness_receive(
            Some(w.bob.online),
            None,
            Assignment::Any,
            ReceiveAmountPolicy::Whatever,
            now() + 86_400,
            vec![PROXY.to_string()],
            1,
            None,
            None,
            None,
        )
        .unwrap();
    let large = Recipient {
        witness_data: Some(WitnessData {
            // leaves enough of the sender's 1,000 sats for a change output
            amount_sat: 330,
            blinding: None,
        }),
        ..blind_recipient(&to_new_output, TO_BOB)
    };
    let small = blind_recipient(&w.bob_invoice, TO_BOB);

    let large_vsize = dry_run_vsize(&mut other, &other_asset, vec![large.clone()]);
    let stuck = w.sponsor.quote(&other_asset, large_vsize).unwrap();
    other.send(
        &other_asset,
        vec![large, sponsor_recipient(&stuck).unwrap()],
    );
    let small_vsize = dry_run_vsize(&mut w.sender, &w.asset_id, vec![small.clone()]);
    assert!(large_vsize > small_vsize);
    let fine = w.sponsor.quote(&w.asset_id, small_vsize).unwrap();
    w.sender
        .send(&w.asset_id, vec![small, sponsor_recipient(&fine).unwrap()]);

    // with no coin left in the pool, both fail to advance
    w.drain_pool();
    let no_funds = |e: Option<&Error>| matches!(e, Some(Error::NoFunds(_)));
    wait_for("both lack funds", || {
        w.bob.refresh();
        let errors = w.sponsor.tick().unwrap();
        no_funds(errors.get(&stuck.quote_id)) && no_funds(errors.get(&fine.quote_id))
    });

    // one coin, enough for the small parent only: it settles while the large one keeps failing
    let coin = package_sats(PRICING.fee_rate, small_vsize, false) + 1_000;
    send_btc(&pool_address, coin as f64 / 100_000_000.0);
    mine(1);
    run_until(&mut w, &fine, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    mine(1);
    run_until(&mut w, &fine, |s| {
        matches!(s, TransferState::Settled { .. })
    });
    assert!(no_funds(w.sponsor.tick().unwrap().get(&stuck.quote_id)));
    assert_eq!(
        *w.sponsor.status(&stuck.quote_id).unwrap(),
        TransferState::Quoted
    );

    // it is tried again, and goes through once the pool has a large enough coin
    send_btc(&pool_address, 0.001);
    mine(1);
    run_until(&mut w, &stuck, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
}

/// The node behind a connection that passes each request and reply to `change`, which returns the
/// reply to give, if any.
fn node_behind(change: impl Fn(&str, String) -> Option<String> + Send + 'static) -> BitcoindRpc {
    node_answering(|_| None, change)
}

/// A node that takes packages and drops them at once.
fn node_dropping_packages() -> BitcoindRpc {
    let taken = r#"{"result":{"package_msg":"success"},"error":null}"#;
    node_answering(
        move |request| request.contains("submitpackage").then(|| taken.to_string()),
        |_, reply| Some(reply),
    )
}

/// Like `node_behind`, but the node never sees the requests that `answer` has a reply for.
fn node_answering(
    answer: impl Fn(&str) -> Option<String> + Send + 'static,
    change: impl Fn(&str, String) -> Option<String> + Send + 'static,
) -> BitcoindRpc {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut auth, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let Some((name, value)) = line.trim().split_once(": ") else {
                    if line.trim().is_empty() {
                        break;
                    }
                    continue;
                };
                match name.to_lowercase().as_str() {
                    "authorization" => auth = value.to_string(),
                    "content-length" => length = value.parse().unwrap(),
                    _ => {}
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            if let Some(reply) = answer(std::str::from_utf8(&body).unwrap()) {
                write!(
                    stream,
                    "HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
                continue;
            }
            let reply = match ureq::post(BITCOIND)
                .set("Authorization", &auth)
                .send_bytes(&body)
            {
                Ok(reply) | Err(ureq::Error::Status(_, reply)) => reply,
                Err(e) => panic!("{e}"),
            };
            let status = reply.status();
            let request = String::from_utf8(body).unwrap();
            let Some(reply) = change(&request, reply.into_string().unwrap()) else {
                continue;
            };
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    BitcoindRpc::new(&url, "user", "default_password")
}

/// The node, dropping the reply to the first `submitpackage` and setting the flag.
fn node_losing_a_reply() -> (BitcoindRpc, Arc<AtomicBool>) {
    let lost = Arc::new(AtomicBool::new(false));
    let flag = lost.clone();
    let node = node_behind(move |request, reply| {
        let lose = request.contains("submitpackage") && !flag.swap(true, Ordering::SeqCst);
        (!lose).then_some(reply)
    });
    (node, lost)
}

#[test]
fn lost_submit_reply_is_recovered() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let (sponsor_node, lost) = node_losing_a_reply();
    let mut w = world_on(sponsor_node);
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);
    let vsize = dry_run_vsize(&mut w.sender, &w.asset_id, vec![to_bob.clone()]);
    let quote = w.sponsor.quote(&w.asset_id, vsize).unwrap();
    let txid = w.sender.send(
        &w.asset_id,
        vec![to_bob, sponsor_recipient(&quote).unwrap()],
    );

    let state = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    assert!(lost.load(Ordering::SeqCst));
    let TransferState::Submitted {
        parent_txid,
        child_txid,
    } = state
    else {
        panic!("{state:?}");
    };
    assert_eq!(parent_txid, txid);
    assert!(in_mempool(&child_txid));
}

/// The RGB proxy behind a connection that can be cut with the flag.
fn cuttable_proxy() -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("rpc://{}/json-rpc", listener.local_addr().unwrap());
    let cut = Arc::new(AtomicBool::new(false));
    let flag = cut.clone();
    thread::spawn(move || {
        for client in listener.incoming() {
            let client = client.unwrap();
            if flag.load(Ordering::SeqCst) {
                continue;
            }
            let proxy = TcpStream::connect("127.0.0.1:3100").unwrap();
            for (mut from, mut to) in [
                (client.try_clone().unwrap(), proxy.try_clone().unwrap()),
                (proxy, client),
            ] {
                thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut to);
                    let _ = to.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    (url, cut)
}

#[test]
fn refresh_failure_is_reported() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let (proxy, cut) = cuttable_proxy();
    w.sender.proxy = proxy;
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);
    let vsize = dry_run_vsize(&mut w.sender, &w.asset_id, vec![to_bob.clone()]);
    let quote = w.sponsor.quote(&w.asset_id, vsize).unwrap();
    w.sender.send(
        &w.asset_id,
        vec![to_bob, sponsor_recipient(&quote).unwrap()],
    );

    // we accept the payment, then wait for the parent: the recipient hasn't accepted yet
    wait_for("payment accepted", || {
        assert!(w.sponsor.tick().unwrap().is_empty());
        transfer(w.sponsor.wallet(), &quote.quote_id).status == TransferStatus::WaitingBroadcast
    });

    cut.store(true, Ordering::SeqCst);
    let errors = w.sponsor.tick().unwrap();
    assert!(
        matches!(errors.get(&quote.quote_id), Some(Error::Rgb(_))),
        "{errors:?}"
    );

    // the transfer carries on once the proxy is back
    cut.store(false, Ordering::SeqCst);
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
}

#[test]
#[ignore = "takes over 5 minutes"]
fn unpaid_quotes_expire_and_free_their_slots() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_times(node(), 60, SUBMIT_WINDOW_SECS);
    send_btc(&w.sponsor.pool().address().to_string(), 0.001);
    mine(1);
    // ask for quotes until the wallet has no room for another invoice
    let mut quotes = vec![];
    let full = loop {
        match w.sponsor.quote(&w.asset_id, 300) {
            Ok(quote) => quotes.push(quote),
            Err(e) => break e,
        }
    };
    assert!(
        matches!(
            full,
            Error::Rgb(rgb_lib::Error::InsufficientAllocationSlots)
        ),
        "{full:?}"
    );
    let state = |w: &World, q: &Quote| w.sponsor.status(&q.quote_id).unwrap().clone();

    // expired on our clock, but the proxy may still take a payment
    let last_expiry = quotes.last().unwrap().expires_at;
    while now() <= last_expiry + 5 {
        sleep(Duration::from_secs(1));
    }
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert!(quotes.iter().all(|q| state(&w, q) == TransferState::Quoted));

    while now() <= last_expiry + 305 {
        sleep(Duration::from_secs(1));
    }
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert!(
        quotes
            .iter()
            .all(|q| state(&w, q) == TransferState::Expired)
    );
    // cancelling one now does nothing, since nothing was paid
    w.sponsor.cancel(&quotes[0].quote_id).unwrap();
    let report = w.sponsor.report(&quotes[0].quote_id).unwrap();
    assert_eq!(report.state, "expired");
    assert_ne!(report.reason.as_deref(), Some("cancelled"));
    w.sponsor.quote(&w.asset_id, 300).unwrap();
}

#[test]
fn package_is_not_submitted_too_late() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_times(node(), 7_200, 60);
    send_btc(&w.sponsor.pool().address().to_string(), 0.001);
    mine(1);
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);
    let vsize = dry_run_vsize(&mut w.sender, &w.asset_id, vec![to_bob.clone()]);
    let quote = w.sponsor.quote(&w.asset_id, vsize).unwrap();
    let quoted_at = now();
    let txid = w.sender.send(
        &w.asset_id,
        vec![to_bob, sponsor_recipient(&quote).unwrap()],
    );
    // paid and released, but the pool is empty until it's too late
    let coins = w.drain_pool();
    wait_for("out of funds", || {
        w.bob.refresh();
        let errors = w.sponsor.tick().unwrap();
        matches!(errors.get(&quote.quote_id), Some(Error::NoFunds(_)))
    });
    coins.iter().for_each(|c| w.sponsor.pool().release(c));
    while now() <= quoted_at + 61 {
        sleep(Duration::from_secs(1));
    }
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(
        *w.sponsor.status(&quote.quote_id).unwrap(),
        TransferState::Expired
    );
    assert!(!in_mempool(&txid));
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert!(report.released);
    assert_eq!(report.reason.unwrap(), "not broadcast in time");
    assert_kept_over_a_restart(w, &quote, "expired");
}

#[test]
fn child_gets_a_coin_of_the_quoted_size_after_a_restart() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);
    let vsize = dry_run_vsize(&mut w.sender, &w.asset_id, vec![to_bob.clone()]);
    // too small for a child at the quoted fee rate, not at the one after the restart
    let quoted = 10;
    let (low, high) = (
        coin_value(PRICING.fee_rate, vsize, None),
        coin_value(quoted, vsize, None),
    );
    let small = Amount::from_sat((low.to_sat() + high.to_sat()) / 2);
    let address = w.sponsor.pool().address().to_string();
    send_btc(&address, 0.001);
    send_btc(&address, small.to_btc());
    mine(1);
    w.sponsor.set_fee_rate(quoted);
    let quote = w.sponsor.quote(&w.asset_id, vsize).unwrap();
    let mut w = w.restart(node());
    let txid = w.sender.send(
        &w.asset_id,
        vec![to_bob, sponsor_recipient(&quote).unwrap()],
    );
    // only the small coin is free
    let above = small + Amount::ONE_SAT;
    let large = w.sponsor.pool().take(&node(), above, above).unwrap();
    assert!(large.value > high);
    wait_for("out of funds", || {
        w.bob.refresh();
        let errors = w.sponsor.tick().unwrap();
        matches!(errors.get(&quote.quote_id), Some(Error::NoFunds(_)))
    });
    assert_eq!(
        *w.sponsor.status(&quote.quote_id).unwrap(),
        TransferState::Quoted
    );

    w.sponsor.pool().release(&large);
    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    assert_eq!(coin_of(&state, txid), large.outpoint);
}

#[test]
fn unconfirmed_input_is_waited_for() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    // the node shows the parent's inputs as unconfirmed until the flag is set
    let confirmed = Arc::new(AtomicBool::new(false));
    let asked = Arc::new(AtomicBool::new(false));
    let (flag, asked_flag) = (confirmed.clone(), asked.clone());
    let mut w = world_on(node_behind(move |request, reply| {
        if !request.contains("gettxout\"") || flag.load(Ordering::SeqCst) {
            return Some(reply);
        }
        asked_flag.store(true, Ordering::SeqCst);
        let mut reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        reply["result"]["confirmations"] = json!(0);
        Some(reply.to_string())
    }));
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);
    let vsize = dry_run_vsize(&mut w.sender, &w.asset_id, vec![to_bob.clone()]);
    let quote = w.sponsor.quote(&w.asset_id, vsize).unwrap();
    let txid = w.sender.send(
        &w.asset_id,
        vec![to_bob, sponsor_recipient(&quote).unwrap()],
    );

    run_until(&mut w, &quote, |s| {
        assert_eq!(*s, TransferState::Quoted);
        asked.load(Ordering::SeqCst)
    });
    assert!(!in_mempool(&txid));
    confirmed.store(true, Ordering::SeqCst);
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    assert!(in_mempool(&txid));
}

#[test]
fn concurrent_transfers_each_get_a_coin() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    assert!(matches!(
        w.sponsor.quote(&w.asset_id, 300),
        Err(Error::NoFunds(_))
    ));

    // one large coin becomes enough coins for all
    send_btc(&w.sponsor.pool().address().to_string(), 0.001);
    mine(1);
    let fan_out = w.sponsor.refill_pool().unwrap().unwrap();
    assert!(in_mempool(&fan_out));
    assert_eq!(w.sponsor.refill_pool().unwrap(), None);
    // not before it confirms
    assert!(matches!(
        w.sponsor.quote(&w.asset_id, 300),
        Err(Error::NoFunds(_))
    ));
    mine(1);
    assert_eq!(w.sponsor.refill_pool().unwrap(), None);

    let mut quotes = vec![];
    for _ in 0..3 {
        let (mut sender, asset_id) = w.add_sender();
        let invoice = w
            .bob
            .wallet
            .blind_receive(
                Some(w.bob.online),
                None,
                Assignment::Any,
                ReceiveAmountPolicy::Whatever,
                now() + 86_400,
                vec![PROXY.to_string()],
                1,
                None,
                None,
            )
            .unwrap();
        let to_bob = blind_recipient(&invoice, TO_BOB);
        let vsize = dry_run_vsize(&mut sender, &asset_id, vec![to_bob.clone()]);
        let quote = w.sponsor.quote(&asset_id, vsize).unwrap();
        sender.send(&asset_id, vec![to_bob, sponsor_recipient(&quote).unwrap()]);
        quotes.push(quote);
    }

    // all are in the mempool at once, then settle together
    for quote in &quotes {
        run_until(&mut w, quote, |s| {
            matches!(s, TransferState::Submitted { .. })
        });
    }
    let mempool = node().call("getrawmempool", json!([])).unwrap();
    assert_eq!(mempool.as_array().unwrap().len(), 6);
    mine(1);
    for quote in &quotes {
        run_until(&mut w, quote, |s| {
            matches!(s, TransferState::Settled { .. })
        });
    }
}

#[test]
fn stuck_pool_split_is_replaced() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    let (pool, store) = (w.sponsor.pool(), &mut Store::in_memory().unwrap());
    send_btc(&pool.address().to_string(), 0.00033);
    mine(1);
    let first = pool.refill(&node(), store, 2).unwrap().unwrap();
    assert_eq!(pool.refill(&node(), store, 2).unwrap(), None);
    // the higher fee leaves enough for 2 coins instead of 3
    let raised = pool.refill(&node(), store, 20).unwrap().unwrap();
    assert!(in_mempool(&raised) && !in_mempool(&first));
    assert_eq!(pool.refill(&node(), store, 20).unwrap(), None);
    mine(1);
    assert_eq!(pool.refill(&node(), store, 20).unwrap(), None);
    let coins = w.drain_pool();
    let whole = coins.iter().filter(|c| c.value == TARGET.coin_value);
    assert_eq!(whole.count(), 2);
}

#[test]
fn refused_pool_split_holds_no_coin() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    let (pool, store) = (w.sponsor.pool(), &mut Store::in_memory().unwrap());
    send_btc(&pool.address().to_string(), 0.001);
    mine(1);
    // below what nodes relay
    assert!(pool.refill(&node(), store, 0).is_err());
    assert_eq!(w.drain_pool().len(), 1);
}

#[test]
fn refused_raise_of_a_pool_split_is_tried_again() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    let (pool, store) = (w.sponsor.pool(), &mut Store::in_memory().unwrap());
    // just enough for 4 coins at 20 sat/vB
    send_btc(&pool.address().to_string(), 0.00044720);
    mine(1);
    let first = pool.refill(&node(), store, 20).unwrap().unwrap();
    // with 3 coins the TX is smaller, so at 21 sat/vB it pays less in total: nodes refuse it
    for _ in 0..2 {
        assert!(pool.refill(&node(), store, 21).is_err());
        assert!(in_mempool(&first));
    }
    assert!(pool.refill(&node(), store, 30).unwrap().is_some());
    assert!(!in_mempool(&first));
}

fn child_of(state: &TransferState) -> Txid {
    match state {
        TransferState::Submitted { child_txid, .. } => *child_txid,
        state => panic!("not submitted: {state:?}"),
    }
}

#[test]
fn fee_is_raised_when_the_market_rises() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let (quote, txid) = w.sponsored_send();
    let state = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    let mut child = child_of(&state);

    let fee_rate_of = |child: &Txid| {
        let entry = |txid: &Txid| {
            node()
                .call("getmempoolentry", json!([txid.to_string()]))
                .unwrap()
        };
        let (parent, child) = (entry(&txid), entry(child));
        assert_eq!(parent["fees"]["base"].as_f64(), Some(0.0));
        let vsize = parent["vsize"].as_u64().unwrap() + child["vsize"].as_u64().unwrap();
        child["fees"]["base"].as_f64().unwrap() * 100_000_000.0 / vsize as f64
    };
    assert!((2.0..2.2).contains(&fee_rate_of(&child)));

    w.sponsor.set_fee_rate(10);
    assert!(w.sponsor.tick().unwrap().is_empty());
    let raised = child_of(w.sponsor.status(&quote.quote_id).unwrap());
    assert!(in_mempool(&txid) && in_mempool(&raised) && !in_mempool(&child));
    assert!((10.0..11.0).contains(&fee_rate_of(&raised)));
    child = raised;

    // above our quoting limit of 20 sat/vB: a paid quote still pays the market rate, which this
    // coin can afford, but there are no new quotes
    w.sponsor.set_fee_rate(100);
    assert!(w.sponsor.tick().unwrap().is_empty());
    let raised = child_of(w.sponsor.status(&quote.quote_id).unwrap());
    assert!(in_mempool(&txid) && in_mempool(&raised) && !in_mempool(&child));
    assert!((100.0..110.0).contains(&fee_rate_of(&raised)));
    child = raised;
    assert!(matches!(
        w.sponsor.quote(&w.asset_id, 300),
        Err(Error::FeeRateTooHigh { .. })
    ));

    // it isn't lowered again, nor submitted at each pass
    w.sponsor.set_fee_rate(2);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(child_of(w.sponsor.status(&quote.quote_id).unwrap()), child);

    mine(1);
    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Settled { .. })
    });
    assert_eq!(
        state,
        TransferState::Settled {
            parent_txid: txid,
            child_txid: Some(child)
        }
    );
}

#[test]
fn lost_raise_reply_is_recovered() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    // the reply to the second submission is lost
    let submissions = Arc::new(AtomicUsize::new(0));
    let count = submissions.clone();
    let mut w = world_on(node_behind(move |request, reply| {
        let lose = request.contains("submitpackage") && count.fetch_add(1, Ordering::SeqCst) == 1;
        (!lose).then_some(reply)
    }));
    let (quote, _) = w.sponsored_send();
    let state = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    let first = child_of(&state);

    w.sponsor.set_fee_rate(10);
    assert!(w.sponsor.tick().unwrap().contains_key(&quote.quote_id));
    assert!(w.sponsor.tick().unwrap().is_empty());
    let raised = child_of(w.sponsor.status(&quote.quote_id).unwrap());
    assert_ne!(raised, first);
    assert!(in_mempool(&raised));
    assert_eq!(submissions.load(Ordering::SeqCst), 2);
}

/// Whether a pass fails because of the database.
fn fails_to_save(w: &mut World, quote: &Quote) -> bool {
    w.bob.refresh();
    let errors = w.sponsor.tick().unwrap();
    matches!(errors.get(&quote.quote_id), Some(Error::Store(_)))
}

#[test]
fn transfer_survives_a_restart_at_each_step() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);
    let vsize = dry_run_vsize(&mut w.sender, &w.asset_id, vec![to_bob.clone()]);
    let quote = w.sponsor.quote(&w.asset_id, vsize).unwrap();

    let mut w = w.restart(node());
    let txid = w.sender.send(
        &w.asset_id,
        vec![to_bob, sponsor_recipient(&quote).unwrap()],
    );
    let state = |w: &World| w.sponsor.report(&quote.quote_id).unwrap().state;
    // the recipient hasn't accepted yet
    wait_for("acked", || {
        w.sponsor.tick().unwrap();
        state(&w) == "acked"
    });

    let mut w = w.restart(node());
    assert_eq!(state(&w), "acked");
    let submitted = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    let child = child_of(&submitted);

    let mut w = w.restart(node());
    assert_eq!(*w.sponsor.status(&quote.quote_id).unwrap(), submitted);
    let paid = mempool_fee(&child);
    mine(1);
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Confirmed { .. })
    });

    let mut w = w.restart(node());
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Settled { .. })
    });
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert_eq!((report.txid, report.child_txid), (Some(txid), Some(child)));

    // finished transfers can still be looked up
    let mut w = w.restart(node());
    assert_eq!(w.sponsor.report(&quote.quote_id).unwrap(), report);
    // and stay in the database for good, with what they brought in and cost
    w.sponsor.forget_finished(0);
    assert!(w.sponsor.report(&quote.quote_id).is_none());
    let earned = w.start.sql("SELECT received_amount FROM quotes");
    assert_eq!(earned, [Some(quote.fee_amount.to_string())]);
    assert_eq!(w.start.paid_sats(), [Some(paid.to_sat().to_string())]);
}

#[test]
fn package_survives_a_lost_reply_and_a_restart() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let (sponsor_node, lost) = node_losing_a_reply();
    let mut w = world_on(sponsor_node);
    let (quote, txid) = w.sponsored_send();
    wait_for("package sent", || {
        w.bob.refresh();
        w.sponsor.tick().unwrap();
        lost.load(Ordering::SeqCst)
    });
    // we never heard whether the node took it
    assert_eq!(
        *w.sponsor.status(&quote.quote_id).unwrap(),
        TransferState::Quoted
    );
    assert!(in_mempool(&txid));

    let mut w = w.restart(node());
    // its coin, one of 3, goes to nobody else, even before the first pass
    let free = w.drain_pool();
    assert_eq!(free.len(), 2);
    for coin in &free {
        w.sponsor.pool().release(coin);
    }

    let submitted = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    let child = child_of(&submitted);
    assert!(in_mempool(&child));
    let mempool = node().call("getrawmempool", json!([])).unwrap();
    assert_eq!(mempool.as_array().unwrap().len(), 2);
    mine(1);
    let confirmed = run_until(&mut w, &quote, |s| {
        !matches!(s, TransferState::Submitted { .. })
    });
    let paid_by = match confirmed {
        TransferState::Confirmed { child_txid, .. } | TransferState::Settled { child_txid, .. } => {
            child_txid
        }
        state => panic!("{state:?}"),
    };
    assert_eq!(paid_by, Some(child));
}

#[test]
fn raised_fee_survives_a_lost_reply_and_a_restart() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    // the reply to the second submission is lost
    let submissions = AtomicUsize::new(0);
    let mut w = world_on(node_behind(move |request, reply| {
        let lose =
            request.contains("submitpackage") && submissions.fetch_add(1, Ordering::SeqCst) == 1;
        (!lose).then_some(reply)
    }));
    let (quote, _) = w.sponsored_send();
    let state = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    let first = child_of(&state);
    w.sponsor.set_fee_rate(10);
    assert!(w.sponsor.tick().unwrap().contains_key(&quote.quote_id));
    assert!(!in_mempool(&first));

    // the market is back at 2 sat/vB, but the raise counts
    let mut w = w.restart(node());
    assert!(w.sponsor.tick().unwrap().is_empty());
    let raised = child_of(w.sponsor.status(&quote.quote_id).unwrap());
    assert!(raised != first && in_mempool(&raised));
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert_eq!(report.fee_rate, Some(10));

    // and can be raised again
    w.sponsor.set_fee_rate(20);
    assert!(w.sponsor.tick().unwrap().is_empty());
    let last = child_of(w.sponsor.status(&quote.quote_id).unwrap());
    assert!(in_mempool(&last) && !in_mempool(&raised));
    mine(1);
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Settled { .. })
    });
}

#[test]
fn pool_split_survives_a_lost_reply_and_a_restart() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node_behind(|request, reply| {
        // nor can we ask whether it took the TX
        let lose = ["sendrawtransaction", "getrawtransaction"];
        (!lose.iter().any(|m| request.contains(m))).then_some(reply)
    }));
    send_btc(&w.sponsor.pool().address().to_string(), 0.001);
    mine(1);
    assert!(w.sponsor.refill_pool().is_err());
    let mempool = || node().call("getrawmempool", json!([])).unwrap();
    let split = mempool();
    assert_eq!(split.as_array().unwrap().len(), 1);

    let mut w = w.restart(node());
    assert!(w.sponsor.pool().is_splitting());
    assert!(w.drain_pool().is_empty());
    assert_eq!(w.sponsor.refill_pool().unwrap(), None);
    assert_eq!(mempool(), split);
    w.sponsor.set_fee_rate(5);
    let raised = w.sponsor.refill_pool().unwrap().unwrap();
    assert_eq!(mempool(), json!([raised.to_string()]));

    // the first version can't confirm any more, the second one does
    let mut w = w.restart(node());
    mine(1);
    assert_eq!(w.sponsor.refill_pool().unwrap(), None);
    assert!(!w.sponsor.pool().is_splitting());
    let coins = w.drain_pool();
    let whole = coins.iter().filter(|c| c.value == TARGET.coin_value);
    assert_eq!(whole.count(), TARGET.coins);
    assert!(w.start.sql("SELECT txid FROM splits").is_empty());
}

#[test]
fn coins_a_split_leaves_alone_are_free_after_a_restart() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let target = Target { coins: 6, ..TARGET };
    let mut w = world_with_empty_pool(node());
    let seed = w.start.pool_seed();
    *w.sponsor.pool() = Pool::from_seed(seed.as_bytes(), Network::Regtest, target);
    let address = w.sponsor.pool().address().to_string();
    send_btc(&address, 0.001);
    send_btc(&address, TARGET.coin_value.to_btc());
    mine(1);
    assert!(w.sponsor.refill_pool().unwrap().is_some());
    w.sponsor.check_ready(300, None).unwrap();

    let mut w = w.restart(node());
    assert!(w.sponsor.pool().is_splitting());
    assert_eq!(w.sponsor.refill_pool().unwrap(), None);
    w.sponsor.check_ready(300, None).unwrap();
    // and only that one
    let free = w.drain_pool();
    assert_eq!(free.len(), 1);
    assert_eq!(free[0].value, TARGET.coin_value);
}

#[test]
fn transfers_are_known_right_after_a_restart() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let request = QuoteRequest {
        asset_id: w.asset_id.clone(),
        vsize: 300,
        topup: None,
        client_ref: Some("5f0c2e9a41d87b36c0e4a9f1d2b7c683".to_string()),
    };
    let quote = w.sponsor.quote_request(&request).unwrap();
    // the first pass waits for a slow look at the pool's coins
    let w = w.restart(node_behind(|request, reply| {
        if request.contains("scantxoutset") {
            sleep(Duration::from_secs(5));
        }
        Some(reply)
    }));
    let (service, thread) = Service::start(w.sponsor, Config::default());
    let report = service.report(&quote.quote_id).unwrap();
    assert_eq!(report.state, "quoted");
    assert!(service.notify(&quote.quote_id));
    // a repeat needs no new proof of work
    let stale = Proof {
        timestamp: 0,
        nonce: "x".to_string(),
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let repeated = rt.block_on(service.quote(request, stale)).unwrap();
    assert_eq!(repeated.quote_id, quote.quote_id);
    service.stop();
    drop(thread.join().unwrap());
}

#[test]
fn quote_withdrawn_just_before_we_stopped_was_not_nacked() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let quotes: Vec<Quote> = (0..2)
        .map(|_| w.sponsor.quote(&w.asset_id, 300).unwrap())
        .collect();
    // as if we had stopped while cancelling them
    for quote in &quotes {
        let wallet = w.sponsor.wallet();
        let transfer = transfer(wallet, &quote.quote_id);
        wallet.withdraw(&transfer).unwrap();
    }
    let mut w = w.restart(node());
    // the wallet may cancel again, before we notice or after
    w.sponsor.cancel(&quotes[0].quote_id).unwrap();
    assert!(w.sponsor.tick().unwrap().is_empty());
    for quote in &quotes {
        let report = w.sponsor.report(&quote.quote_id).unwrap();
        assert_eq!(report.state, "expired");
        assert_eq!(report.reason.as_deref(), Some("cancelled"));
        w.sponsor.cancel(&quote.quote_id).unwrap();
    }
}

#[test]
fn nothing_is_sent_that_could_not_be_saved() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    let mempool = || node().call("getrawmempool", json!([])).unwrap();
    send_btc(&w.sponsor.pool().address().to_string(), 0.001);
    mine(1);

    w.start.sql(
        "CREATE TRIGGER full BEFORE INSERT ON splits BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    );
    assert!(matches!(w.sponsor.refill_pool(), Err(Error::Store(_))));
    assert_eq!(mempool(), json!([]));
    w.start.sql("DROP TRIGGER full");
    assert!(w.sponsor.refill_pool().unwrap().is_some());
    mine(1);
    assert_eq!(w.sponsor.refill_pool().unwrap(), None);

    // an unsaved quote leaves no invoice behind
    w.start.sql(
        "CREATE TRIGGER full BEFORE INSERT ON quotes BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    );
    for _ in 0..30 {
        let quote = w.sponsor.quote(&w.asset_id, 300);
        assert!(matches!(quote, Err(Error::Store(_))), "{quote:?}");
    }
    w.start.sql("DROP TRIGGER full");

    w.start.sql(
        "CREATE TRIGGER full BEFORE INSERT ON children BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    );
    let (quote, txid) = w.sponsored_send();
    wait_for("package not saved", || fails_to_save(&mut w, &quote));
    assert!(fails_to_save(&mut w, &quote));
    assert!(!in_mempool(&txid));
    w.start.sql("DROP TRIGGER full");
    let submitted = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);

    // nor is a raise
    w.start.sql(
        "CREATE TRIGGER full BEFORE INSERT ON children BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    );
    w.sponsor.set_fee_rate(10);
    for _ in 0..2 {
        assert!(fails_to_save(&mut w, &quote));
        assert!(in_mempool(&child_of(&submitted)));
    }
    w.start.sql("DROP TRIGGER full");
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert!(!in_mempool(&child_of(&submitted)));
}

#[test]
fn invoice_without_a_quote_is_withdrawn_at_the_start() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let quote = w.sponsor.quote(&w.asset_id, 300).unwrap();
    // as if we had stopped before saving the quote
    let wallet = w.sponsor.wallet();
    let unseen = wallet.invoice(&w.asset_id, 1, now() + 7_200).unwrap();

    let mut w = w.restart(node());
    let mut status = |id: &str| transfer(w.sponsor.wallet(), id).status;
    assert_eq!(status(&unseen.recipient_id), TransferStatus::Failed);
    assert_eq!(status(&quote.quote_id), TransferStatus::WaitingCounterparty);
}

#[test]
fn transfer_is_only_found_for_its_own_invoice() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let wallet = w.sponsor.wallet();
    let [ours, other] = [1, 2].map(|amount| {
        let invoice = wallet.invoice(&w.asset_id, amount, now() + 7_200);
        invoice.unwrap()
    });
    let find = |idx| {
        let found = wallet.transfer(&w.asset_id, &ours.recipient_id, idx);
        found.unwrap().map(|t| t.recipient_id.unwrap())
    };
    let id = ours.recipient_id.clone();
    assert_eq!(find(ours.batch_transfer_idx), Some(id));
    assert_eq!(find(other.batch_transfer_idx), None);
    assert_eq!(find(i32::MAX), None);
}

#[test]
fn dropped_package_is_submitted_again() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    // while the flag is set, the node doesn't know any TX, until the next submission
    let dropped = Arc::new(AtomicBool::new(false));
    let submissions = Arc::new(AtomicUsize::new(0));
    let (flag, count) = (dropped.clone(), submissions.clone());
    let mut w = world_on(node_behind(move |request, reply| {
        if request.contains("submitpackage") {
            count.fetch_add(1, Ordering::SeqCst);
            flag.store(false, Ordering::SeqCst);
        } else if request.contains("getrawtransaction") && flag.load(Ordering::SeqCst) {
            return Some(r#"{"result":null,"error":{"code":-5,"message":"gone"}}"#.to_string());
        }
        Some(reply)
    }));
    let (quote, _) = w.sponsored_send();
    let state = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(submissions.load(Ordering::SeqCst), 1);

    dropped.store(true, Ordering::SeqCst);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(submissions.load(Ordering::SeqCst), 2);
    assert_eq!(*w.sponsor.status(&quote.quote_id).unwrap(), state);
}

#[test]
fn dropped_package_expires_once_too_late() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    // once the flag is set, the node doesn't know any TX
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = dropped.clone();
    let sponsor_node = node_behind(move |request, reply| {
        if request.contains("getrawtransaction") && flag.load(Ordering::SeqCst) {
            return Some(r#"{"result":null,"error":{"code":-5,"message":"gone"}}"#.to_string());
        }
        Some(reply)
    });
    let mut w = world_with_times(sponsor_node, 7_200, 60);
    send_btc(&w.sponsor.pool().address().to_string(), 0.001);
    mine(1);
    let quoted_at = now();
    let (quote, txid) = w.sponsored_send();
    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    let coin = coin_of(&state, txid);
    dropped.store(true, Ordering::SeqCst);
    while now() <= quoted_at + 61 {
        sleep(Duration::from_secs(1));
    }
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(
        *w.sponsor.status(&quote.quote_id).unwrap(),
        TransferState::Expired
    );
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert!(report.released);
    assert_eq!(
        report.reason.as_deref(),
        Some("dropped, and too late to submit again")
    );
    // an old copy of the package may still confirm
    assert!(!w.drain_pool().iter().any(|c| c.outpoint == coin));
    w.sponsor.forget_finished(0);
    assert!(w.sponsor.status(&quote.quote_id).is_ok());

    // also after a restart, on a node that has the package
    let mut w = assert_kept_over_a_restart(w, &quote, "expired");
    assert!(!w.drain_pool().iter().any(|c| c.outpoint == coin));
    w.sponsor.forget_finished(0);
    assert!(w.sponsor.status(&quote.quote_id).is_ok());

    // and here does: its coin is spent, and the transfer forgotten
    let fee = mempool_fee(&child_of(&state));
    mine(1);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(w.start.paid_sats(), [Some(fee.to_sat().to_string())]);
    w.sponsor.forget_finished(0);
    assert!(w.sponsor.status(&quote.quote_id).is_err());
}

/// Restart past the deadline of the only quote, by `secs`.
fn restart_past_the_deadline(w: World, secs: u64, node: BitcoindRpc) -> World {
    w.start.sql(match secs {
        1_800 => "UPDATE quotes SET submit_by = unixepoch() - 1800",
        7_200 => "UPDATE quotes SET submit_by = unixepoch() - 7200",
        _ => unreachable!(),
    });
    w.restart(node)
}

fn mempool() -> Vec<Txid> {
    let txids = node().call("getrawmempool", json!([])).unwrap();
    serde_json::from_value(txids).unwrap()
}

#[test]
fn coin_of_an_expired_package_is_reclaimed() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_on(node_dropping_packages());
    let (quote, _) = w.sponsored_send();
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    let coin = w.start.sql("SELECT coin FROM quotes")[0].clone().unwrap();
    let coin = OutPoint::from_str(&coin).unwrap();
    let is_free = |w: &mut World| {
        let free = w.drain_pool();
        free.iter().for_each(|c| w.sponsor.pool().release(c));
        free.iter().any(|c| c.outpoint == coin)
    };

    // the others may still get the transfer through
    let mut w = restart_past_the_deadline(w, 1_800, node());
    for _ in 0..2 {
        assert!(w.sponsor.tick().unwrap().is_empty());
    }
    let state = |w: &World| w.sponsor.status(&quote.quote_id).unwrap().clone();
    assert_eq!(state(&w), TransferState::Expired);
    assert!(mempool().is_empty() && !is_free(&mut w));

    let mut w = restart_past_the_deadline(w, 7_200, node());
    assert!(w.sponsor.tick().unwrap().is_empty());
    let first = mempool();
    assert_eq!(first.len(), 1);
    let tx = get_tx(&first[0]);
    assert_eq!(tx.input.len(), 1);
    assert_eq!(tx.input[0].previous_output, coin);
    let pool = w.sponsor.pool().address().script_pubkey();
    assert!(tx.output.iter().all(|o| o.script_pubkey == pool));

    // sent once, also after a restart
    let mut w = w.restart(node());
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(mempool(), first);
    // its fee follows the market up, not down
    w.sponsor.set_fee_rate(10);
    assert!(w.sponsor.tick().unwrap().is_empty());
    let raised = mempool();
    assert!(raised.len() == 1 && raised != first);
    w.sponsor.set_fee_rate(2);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(mempool(), raised);
    assert!(!is_free(&mut w));
    w.sponsor.forget_finished(0);
    assert_eq!(state(&w), TransferState::Expired);

    // back in the pool, less the fee
    let value = get_tx(&raised[0]).output[0].value;
    mine(1);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(w.start.paid_sats(), [None]);
    w.sponsor.forget_finished(0);
    assert!(w.sponsor.status(&quote.quote_id).is_err());
    w.sponsor.refill_pool().unwrap();
    let free = w.drain_pool();
    assert_eq!(free.len(), 3);
    assert!(free.iter().any(|c| c.value == value));
}

#[test]
fn coin_being_reclaimed_is_not_free_if_the_parent_is_double_spent() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_on(node_dropping_packages());
    let (quote, conflict) = w.sponsored_send_with_conflict();
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    let mut w = restart_past_the_deadline(w, 7_200, node());
    w.sponsor.refill_pool().unwrap();
    for _ in 0..2 {
        assert!(w.sponsor.tick().unwrap().is_empty());
    }
    let reclaim = mempool();
    assert_eq!(reclaim.len(), 1);
    assert_eq!(w.sponsor.free_coins().0, 2);

    mine_tx(&conflict);
    assert_eq!(mempool(), reclaim);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(w.sponsor.free_coins().0, 2);
    w.sponsor.forget_finished(0);
    assert!(w.sponsor.status(&quote.quote_id).is_ok());
    mine(1);
    assert!(w.sponsor.tick().unwrap().is_empty());
    w.sponsor.forget_finished(0);
    assert!(w.sponsor.status(&quote.quote_id).is_err());
}

#[test]
fn coin_is_not_reclaimed_while_the_node_has_the_package() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let (quote, _) = w.sponsored_send();
    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    let fee = mempool_fee(&child_of(&state));
    // expired on a node that doesn't know any TX, and then the package is back
    let forgetful = node_behind(|request, reply| {
        let unknown = r#"{"result":null,"error":{"code":-5,"message":"gone"}}"#;
        Some(match request.contains("getrawtransaction") {
            true => unknown.to_string(),
            false => reply,
        })
    });
    let mut w = restart_past_the_deadline(w, 7_200, forgetful);
    assert!(w.sponsor.tick().unwrap().is_empty());
    let mut w = assert_kept_over_a_restart(w, &quote, "expired");
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(mempool().len(), 2);
    assert!(in_mempool(&child_of(&state)));
    mine(1);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(w.start.paid_sats(), [Some(fee.to_sat().to_string())]);
}

#[test]
fn fee_is_not_raised_past_the_deadline() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_times(node(), 7_200, 60);
    send_btc(&w.sponsor.pool().address().to_string(), 0.001);
    mine(1);
    let quoted_at = now();
    let (quote, txid) = w.sponsored_send();
    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    let child = child_of(&state);
    while now() <= quoted_at + 61 {
        sleep(Duration::from_secs(1));
    }
    // the parent may confirm too late, and the transfer fail
    w.sponsor.set_fee_rate(10);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(child_of(w.sponsor.status(&quote.quote_id).unwrap()), child);
    assert!(in_mempool(&txid) && in_mempool(&child));
}

/// The pool coin that the child of `state` spends.
fn coin_of(state: &TransferState, parent: Txid) -> OutPoint {
    let child = match state {
        TransferState::Confirmed {
            child_txid: Some(child_txid),
            ..
        } => *child_txid,
        state => child_of(state),
    };
    let child = get_tx(&child);
    let coin = child
        .input
        .iter()
        .find(|i| i.previous_output.txid != parent);
    coin.unwrap().previous_output
}

/// Take the last block out of the chain, as a reorg does. Its TXs go back to the mempool, if the
/// node takes them.
fn invalidate_tip() {
    let tip = node().call("getbestblockhash", json!([])).unwrap();
    node().call("invalidateblock", json!([tip])).unwrap();
}

/// Run until the parent confirms, and stop before the transfer can settle.
fn run_until_confirmed(w: &mut World, quote: &Quote) -> TransferState {
    run_until(w, quote, |s| matches!(s, TransferState::Submitted { .. }));
    mine(1);
    let state = run_until(w, quote, |s| {
        *s != TransferState::Quoted && !matches!(s, TransferState::Submitted { .. })
    });
    assert!(
        matches!(state, TransferState::Confirmed { .. }),
        "{state:?}"
    );
    state
}

#[test]
fn reorg_takes_a_confirmed_transfer_back_to_submitted() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let (quote, txid) = w.sponsored_send();
    run_until_confirmed(&mut w, &quote);

    invalidate_tip();
    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    assert!(in_mempool(&txid) && in_mempool(&child_of(&state)));
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert_eq!((report.state, report.confirmations), ("submitted", Some(0)));

    mine(1);
    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Settled { .. })
    });
    assert!(
        matches!(state, TransferState::Settled { parent_txid, child_txid: Some(_) } if parent_txid == txid)
    );
    // the coin of our child isn't held any more: the other two and its change are free
    assert_eq!(w.drain_pool().len(), 3);
}

#[test]
fn reorg_with_a_conflict_makes_a_confirmed_transfer_unpaid() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let (quote, conflict) = w.sponsored_send_with_conflict();
    run_until_confirmed(&mut w, &quote);

    // the other branch has a TX that spends the parent's input
    invalidate_tip();
    mine_tx(&conflict);
    let state = run_until(&mut w, &quote, |s| {
        !matches!(
            s,
            TransferState::Confirmed { .. } | TransferState::Submitted { .. }
        )
    });
    assert!(matches!(state, TransferState::Unpaid(_)), "{state:?}");
    assert_eq!(w.sponsor.report(&quote.quote_id).unwrap().state, "unpaid");
    // our child's coin is free again, besides the conflict's output to the pool
    assert_eq!(w.drain_pool().len(), 4);
}

#[test]
fn reorg_past_the_deadline_expires_a_confirmed_transfer() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    // once the flag is set, the node doesn't know any TX: the package didn't come back
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = dropped.clone();
    let sponsor_node = node_behind(move |request, reply| {
        if request.contains("getrawtransaction") && flag.load(Ordering::SeqCst) {
            return Some(r#"{"result":null,"error":{"code":-5,"message":"gone"}}"#.to_string());
        }
        Some(reply)
    });
    let mut w = world_with_times(sponsor_node, 7_200, 60);
    send_btc(&w.sponsor.pool().address().to_string(), 0.001);
    mine(1);
    let quoted_at = now();
    let (quote, txid) = w.sponsored_send();
    let coin = coin_of(&run_until_confirmed(&mut w, &quote), txid);
    while now() <= quoted_at + 61 {
        sleep(Duration::from_secs(1));
    }

    assert!(w.start.paid_sats()[0].is_some());

    invalidate_tip();
    dropped.store(true, Ordering::SeqCst);
    // saved in one go
    w.start.sql(
        "CREATE TRIGGER halfway BEFORE UPDATE ON quotes
         WHEN NEW.progress = 'dropped' AND NEW.state != 'expired'
         BEGIN SELECT RAISE(ABORT, 'halfway'); END",
    );
    let state = run_until(&mut w, &quote, |s| {
        !matches!(s, TransferState::Confirmed { .. })
    });
    assert_eq!(state, TransferState::Expired);
    // our child is out of the chain again
    assert_eq!(w.start.paid_sats(), [None]);
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert_eq!(
        report.reason.as_deref(),
        Some("dropped, and too late to submit again")
    );
    // our package may still confirm on the other branch
    assert!(!w.drain_pool().iter().any(|c| c.outpoint == coin));
    let mut w = assert_kept_over_a_restart(w, &quote, "expired");
    assert!(!w.drain_pool().iter().any(|c| c.outpoint == coin));
}

#[test]
fn refused_package_holds_no_coin() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let to_bob = blind_recipient(&w.bob_invoice, TO_BOB);
    let vsize = dry_run_vsize(&mut w.sender, &w.asset_id, vec![to_bob.clone()]);
    let quote = w.sponsor.quote(&w.asset_id, vsize).unwrap();
    let recipients = vec![to_bob, sponsor_recipient(&quote).unwrap()];
    let psbt = w.sender.send_begin(&w.asset_id, recipients, false);
    let signed = w.sender.wallet.sign_psbt(psbt, None).unwrap();
    // an invalid signature, which doesn't change the TXID
    let mut signed = Psbt::from_str(&signed).unwrap();
    let witness = signed.inputs[0].final_script_witness.as_mut().unwrap();
    let mut items = witness.to_vec();
    items[0][10] ^= 1;
    *witness = Witness::from_slice(&items);
    let sender = &mut w.sender;
    sender
        .wallet
        .send_end(sender.online, signed.to_string())
        .unwrap();

    // it can never be valid, so the transfer ends rather than counting against a coin
    let state = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    assert_eq!(
        state,
        TransferState::Unpaid("the parent's scripts fail".to_string())
    );
    assert_eq!(w.drain_pool().len(), 3);
}

#[test]
fn parent_double_spent_after_submitting_frees_its_coin() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let (quote, conflict) = w.sponsored_send_with_conflict();
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    mine_tx(&conflict);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(
        *w.sponsor.status(&quote.quote_id).unwrap(),
        TransferState::Unpaid("input 0 spent or unknown".to_string())
    );
    let coins = w.drain_pool();
    assert_eq!(
        coins
            .iter()
            .filter(|c| c.value == Amount::from_sat(100_000))
            .count(),
        3
    );
}

#[test]
fn child_tops_up_the_sender() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let (topup, script) = topup_request(&mut w.sender);

    // refused before any invoice is issued
    let refused = |t: TopupRequest, w: &mut World| {
        let quote = w.sponsor.quote_topup(&w.asset_id, 300, Some(&t));
        matches!(quote, Err(Error::InvalidTopup { .. }))
    };
    let mainnet = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".to_string();
    for t in [
        TopupRequest {
            address: mainnet,
            ..topup.clone()
        },
        TopupRequest {
            sats: 329,
            ..topup.clone()
        },
        TopupRequest {
            sats: PRICING.max_topup_sats + 1,
            ..topup.clone()
        },
    ] {
        assert!(refused(t.clone(), &mut w), "{t:?}");
    }

    let (quote, txid) = w.sponsored_send_topped_up(Some(&topup));
    assert_eq!(quote.topup.as_ref().unwrap().sats, 3_000);
    assert_eq!(
        quote.fee_amount,
        PRICING.asset_fee(quote.max_vsize, None) + 43 * PRICING.fee_rate + 3_000
    );
    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
    let child_txid = child_of(&state);
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert_eq!(report.topup_txid, Some(child_txid));
    // the top-up is kept over a restart
    let mut w = assert_kept_over_a_restart(w, &quote, "submitted");
    let paid = TxOut {
        value: Amount::from_sat(3_000),
        script_pubkey: script,
    };
    assert!(get_tx(&child_txid).output.contains(&paid));

    mine(1);
    wait_for("everybody settles", || {
        w.sender.refresh();
        w.bob.refresh();
        w.sponsor.tick().unwrap();
        w.sponsor.report(&quote.quote_id).unwrap().state == "settled"
            && w.sender.sender_status(&txid) == TransferStatus::Settled
    });
    assert_eq!(
        w.sponsor.report(&quote.quote_id).unwrap().topup_txid,
        Some(child_txid)
    );
    // the sender's wallet can spend it
    assert!(has_colored_coin(&mut w.sender, 3_000));
}

#[test]
fn topup_is_sent_on_its_own_if_somebody_else_pays() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let mut stranger = Pool::from_seed(&now().to_le_bytes(), Network::Regtest, TARGET);
    send_btc(&stranger.address().to_string(), 0.001);
    mine(1);
    let (topup, script) = topup_request(&mut w.sender);
    let (quote, txid) = w.sponsored_send_topped_up(Some(&topup));
    let mut parent = None;
    wait_for("parent released", || {
        w.bob.refresh();
        w.sponsor.wallet().refresh().unwrap();
        parent = w.sponsor.wallet().released_parent(&quote.quote_id).unwrap();
        parent.is_some()
    });
    let parent = parent.unwrap();
    let coin = stranger
        .take(&node(), Amount::ONE_SAT, Amount::ONE_SAT)
        .unwrap();
    let child = build_child(&parent, &coin, &stranger, Amount::from_sat(2_000), None).unwrap();
    node().submit_package(&parent, &child).unwrap();
    mine(1);
    let state = run_until(&mut w, &quote, |s| {
        matches!(
            s,
            TransferState::Confirmed { .. } | TransferState::Settled { .. }
        )
    });
    assert!(matches!(
        state,
        TransferState::Confirmed {
            child_txid: None,
            ..
        } | TransferState::Settled {
            child_txid: None,
            ..
        }
    ));

    // the next pass sends it
    assert!(w.sponsor.tick().unwrap().is_empty());
    let topup_txid = w.sponsor.report(&quote.quote_id).unwrap().topup_txid;
    let topup_txid = topup_txid.expect("top-up sent");
    assert_ne!(topup_txid, txid);
    assert!(in_mempool(&topup_txid));
    let paid = TxOut {
        value: Amount::from_sat(3_000),
        script_pubkey: script,
    };
    assert!(get_tx(&topup_txid).output.contains(&paid));
    // and only once, even after a restart
    assert!(w.sponsor.tick().unwrap().is_empty());
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert_eq!(report.topup_txid, Some(topup_txid));
    let mut w = assert_kept_over_a_restart(w, &quote, report.state);
    assert!(w.sponsor.tick().unwrap().is_empty());
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert_eq!(report.topup_txid, Some(topup_txid));

    mine(1);
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Settled { .. })
    });
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert!(node().tx_confirmations(&topup_txid).unwrap().unwrap() > 0);
    assert!(has_colored_coin(&mut w.sender, 3_000));
}

fn assert_submitted_by_others(w: &World, quote: &Quote, txid: Txid) {
    assert_eq!(
        *w.sponsor.status(&quote.quote_id).unwrap(),
        TransferState::SubmittedByOthers { parent_txid: txid }
    );
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    assert_eq!(report.state, "submitted");
    assert_eq!((report.txid, report.child_txid), (Some(txid), None));
    assert_eq!((report.fee_rate, report.confirmations), (None, Some(0)));
}

#[test]
fn parent_paid_by_somebody_else_settles() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let mut stranger = Pool::from_seed(&now().to_le_bytes(), Network::Regtest, TARGET);
    send_btc(&stranger.address().to_string(), 0.001);
    mine(1);
    let (quote, txid) = w.sponsored_send();
    let mut parent = None;
    wait_for("parent released", || {
        w.bob.refresh();
        w.sponsor.wallet().refresh().unwrap();
        parent = w.sponsor.wallet().released_parent(&quote.quote_id).unwrap();
        parent.is_some()
    });
    let parent = parent.unwrap();
    let coin = stranger
        .take(&node(), Amount::ONE_SAT, Amount::ONE_SAT)
        .unwrap();
    let child = build_child(&parent, &coin, &stranger, Amount::from_sat(2_000), None).unwrap();
    node().submit_package(&parent, &child).unwrap();

    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_submitted_by_others(&w, &quote, txid);
    let mut w = assert_kept_over_a_restart(w, &quote, "submitted");
    mine(1);
    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Settled { .. })
    });
    assert_eq!(
        state,
        TransferState::Settled {
            parent_txid: txid,
            child_txid: None
        }
    );
    // and we kept our coins
    assert_eq!(w.drain_pool().len(), 3);
}

#[test]
fn parent_confirmed_before_its_release_to_us_settles() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let mut stranger = Pool::from_seed(&now().to_le_bytes(), Network::Regtest, TARGET);
    send_btc(&stranger.address().to_string(), 0.001);
    mine(1);
    let (quote, txid) = w.sponsored_send();
    // we accept first, so the parent is released to the recipient before us
    wait_for("payment accepted", || {
        assert!(w.sponsor.tick().unwrap().is_empty());
        transfer(w.sponsor.wallet(), &quote.quote_id).status == TransferStatus::WaitingBroadcast
    });
    let mut parent = None;
    wait_for("parent released", || {
        w.bob.refresh();
        let id = w.bob_invoice.recipient_id.clone();
        parent = w.bob.wallet.get_received_signed_tx(id).unwrap();
        parent.is_some()
    });
    let parent = deserialize_hex(&parent.unwrap()).unwrap();
    let coin = stranger
        .take(&node(), Amount::ONE_SAT, Amount::ONE_SAT)
        .unwrap();
    let child = build_child(&parent, &coin, &stranger, Amount::from_sat(2_000), None).unwrap();
    node().submit_package(&parent, &child).unwrap();
    // followed from `acked` on, though it hasn't been released to us
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert!(
        w.sponsor
            .wallet()
            .released_parent(&quote.quote_id)
            .unwrap()
            .is_none()
    );
    assert_submitted_by_others(&w, &quote, txid);
    mine(1);
    // until the indexer has the block, our wallet would still ask the proxy
    sleep(Duration::from_secs(5));

    let state = run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Settled { .. })
    });
    assert_eq!(
        state,
        TransferState::Settled {
            parent_txid: txid,
            child_txid: None
        }
    );
}

#[test]
fn fee_is_raised_as_far_as_the_coin_goes() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    send_btc(&w.sponsor.pool().address().to_string(), 0.00005);
    mine(1);
    let (quote, _) = w.sponsored_send();
    let state = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);

    // 20 sat/vB would cost more than the 5,000 sats of the coin
    w.sponsor.set_fee_rate(20);
    assert!(w.sponsor.tick().unwrap().is_empty());
    let raised = child_of(w.sponsor.status(&quote.quote_id).unwrap());
    assert_ne!(raised, child_of(&state));
    let entry = node()
        .call("getmempoolentry", json!([raised.to_string()]))
        .unwrap();
    assert!(entry["fees"]["base"].as_f64().unwrap() > 0.00003);
    // and it stays there
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(child_of(w.sponsor.status(&quote.quote_id).unwrap()), raised);
}

#[test]
fn quote_paid_above_the_limit_is_still_submitted() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    // enough for our limit of 20 sat/vB, not for the market's 100
    send_btc(&w.sponsor.pool().address().to_string(), 0.0002);
    mine(1);
    let (quote, _) = w.sponsored_send();
    w.sponsor.set_fee_rate(100);
    let state = run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    assert!(
        matches!(state, TransferState::Submitted { .. }),
        "{state:?}"
    );
    let report = w.sponsor.report(&quote.quote_id).unwrap();
    let paid = report.fee_rate.unwrap();
    assert!((20..100).contains(&paid), "{paid}");
}

#[test]
fn coin_leaves_room_to_raise_the_fee() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    // both can pay now, but only one at our limit of 20 sat/vB
    for btc in [0.00005, 0.0002] {
        send_btc(&w.sponsor.pool().address().to_string(), btc);
    }
    mine(1);
    let (quote, _) = w.sponsored_send();
    run_until(&mut w, &quote, |s| *s != TransferState::Quoted);
    w.sponsor.set_fee_rate(20);
    assert!(w.sponsor.tick().unwrap().is_empty());
    let raised = child_of(w.sponsor.status(&quote.quote_id).unwrap());
    let entry = node()
        .call("getmempoolentry", json!([raised.to_string()]))
        .unwrap();
    assert!(entry["fees"]["base"].as_f64().unwrap() > 0.00005);
}

#[test]
fn parent_broadcast_during_the_checks_is_followed() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    // while the flag is set, the node shows the parent's inputs as spent, but not the parent yet
    let spent = Arc::new(AtomicBool::new(true));
    let asked = Arc::new(AtomicBool::new(false));
    let (flag, asked_flag) = (spent.clone(), asked.clone());
    let mut w = world_on(node_behind(move |request, reply| {
        let with_mempool = request.contains("gettxout\"") && request.contains("true]");
        if !with_mempool || !flag.load(Ordering::SeqCst) {
            return Some(reply);
        }
        asked_flag.store(true, Ordering::SeqCst);
        Some(r#"{"result":null,"error":null}"#.to_string())
    }));
    let (quote, _) = w.sponsored_send();
    run_until(&mut w, &quote, |s| {
        assert_eq!(*s, TransferState::Quoted);
        asked.load(Ordering::SeqCst)
    });
    spent.store(false, Ordering::SeqCst);
    run_until(&mut w, &quote, |s| {
        matches!(s, TransferState::Submitted { .. })
    });
}

#[test]
fn parent_double_spent_before_submitting_is_not_paid() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let (quote, conflict) = w.sponsored_send_with_conflict();
    let coins = w.drain_pool();
    wait_for("out of funds", || {
        w.bob.refresh();
        let errors = w.sponsor.tick().unwrap();
        matches!(errors.get(&quote.quote_id), Some(Error::NoFunds(_)))
    });
    coins.iter().for_each(|c| w.sponsor.pool().release(c));

    // in the mempool it can still be replaced
    node()
        .call("sendrawtransaction", json!([conflict]))
        .unwrap();
    assert!(w.sponsor.tick().unwrap().is_empty());
    let state = |w: &World| w.sponsor.status(&quote.quote_id).unwrap().clone();
    assert_eq!(state(&w), TransferState::Quoted);
    mine(1);
    assert!(w.sponsor.tick().unwrap().is_empty());
    assert_eq!(
        state(&w),
        TransferState::Unpaid("input 0 spent or unknown".to_string())
    );
}

#[test]
fn tx_is_not_unknown_while_the_node_indexes_or_starts() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let unknown = Txid::from_str(&"ab".repeat(32)).unwrap();
    assert_eq!(node().tx_confirmations(&unknown).unwrap(), None);
    // the errors must be the node's, not those of a proxy that panicked
    let busy = "Blockchain transactions are still in the process of being indexed.";
    let indexing = node_behind(|request, reply| {
        if !request.contains("getrawtransaction") {
            return Some(reply);
        }
        let done = "Use gettransaction for wallet transactions.";
        assert!(reply.contains(done), "{reply}");
        Some(reply.replace(done, busy))
    });
    let error = indexing.tx_confirmations(&unknown).unwrap_err().to_string();
    assert!(error.contains(busy), "{error}");

    let starting = node_behind(|request, reply| {
        if !request.contains("getmempoolinfo") {
            return Some(reply);
        }
        let loaded = r#""loaded":true"#;
        assert!(reply.contains(loaded), "{reply}");
        Some(reply.replace(loaded, r#""loaded":false"#))
    });
    let error = starting.tx_confirmations(&unknown).unwrap_err().to_string();
    assert!(error.contains("the mempool is still loading"), "{error}");
}

/// The API of a running Fee Sponsor.
struct Api {
    url: String,
    _rt: tokio::runtime::Runtime,
}

impl Api {
    /// Serve `sponsor`, with a pass every `poll_secs`, and wait for the first.
    fn serve(sponsor: Sponsor, poll_secs: u64) -> Self {
        let config = Config {
            poll: Duration::from_secs(poll_secs),
            ..Default::default()
        };
        let (service, _thread) = Service::start(sponsor, config);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let url = format!("http://{}/json-rpc", listener.local_addr().unwrap());
        rt.spawn(async { axum::serve(listener, api::router(service)).await.unwrap() });
        let api = Self { url, _rt: rt };
        wait_for("first pass", || {
            api.call("asset.list", json!({}))["result"]["assets"] != json!([])
        });
        api
    }

    fn call(&self, method: &str, params: Value) -> Value {
        ureq::post(&self.url)
            .send_json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .unwrap()
            .into_json()
            .unwrap()
    }

    /// `params` with a fresh `client_ref` and a proof of work at the current difficulty.
    fn proved(&self, params: Value) -> Value {
        let info = self.call("server.info", json!({}));
        let difficulty = info["result"]["pow_difficulty"].as_str().unwrap();
        self.proved_at(params, difficulty.parse().unwrap())
    }

    fn proved_at(&self, mut params: Value, difficulty: u32) -> Value {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let count = COUNT.fetch_add(1, Ordering::SeqCst);
        let client_ref = format!("{:032x}", now() as usize * 1_000 + count);
        let proof = Proof::solve(&client_ref, now(), difficulty);
        let map = params.as_object_mut().unwrap();
        map.insert("client_ref".to_string(), json!(client_ref));
        map.insert(
            "pow_timestamp".to_string(),
            json!(proof.timestamp.to_string()),
        );
        map.insert("pow_nonce".to_string(), json!(proof.nonce));
        params
    }

    /// `quote.create` with a proof of work, made again as a wallet does if the difficulty rose
    /// since `server.info` gave it.
    fn create(&self, params: Value) -> Value {
        let reply = self.call("quote.create", self.proved(params.clone()));
        if reply["error"]["code"] != -1105 {
            return reply;
        }
        let difficulty = reply["error"]["data"]["pow_difficulty"].as_str().unwrap();
        let params = self.proved_at(params, difficulty.parse().unwrap());
        self.call("quote.create", params)
    }

    fn quote(&self, asset_id: &str, vsize: u64) -> Quote {
        let params = json!({"asset_id": asset_id, "vsize": vsize.to_string()});
        let reply = self.create(params);
        let text = |name: &str| {
            let value = reply["result"][name].as_str();
            value.unwrap_or_else(|| panic!("{reply}")).to_string()
        };
        Quote {
            quote_id: text("quote_id"),
            asset_id: text("asset_id"),
            fee_amount: text("fee_amount").parse().unwrap(),
            invoice: Invoice::new(text("invoice")).unwrap(),
            max_vsize: text("max_vsize").parse().unwrap(),
            expires_at: text("expires_at").parse().unwrap(),
            topup: None,
            client_ref: None,
        }
    }

    fn status(&self, quote: &Quote) -> Value {
        self.call("transfer.status", json!({"quote_id": quote.quote_id}))["result"].clone()
    }

    /// Wait until the transfer gets to `state`.
    fn wait_until(&self, quote: &Quote, state: &str, mut meanwhile: impl FnMut()) -> Value {
        wait_for(state, || {
            meanwhile();
            self.status(quote)["state"] == state
        });
        self.status(quote)
    }
}

#[test]
fn sponsored_send_over_the_api_settles() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let World {
        mut sender,
        mut bob,
        bob_invoice,
        sponsor,
        asset_id,
        start: _start,
    } = world();
    let api = Api::serve(sponsor, 1);
    assert_eq!(
        api.call("server.info", json!({}))["result"]["accepting_quotes"],
        true
    );
    let assets = api.call("asset.list", json!({}));
    let accepted = &assets["result"]["assets"][0];
    assert_eq!(accepted["asset_id"], asset_id);

    let to_bob = blind_recipient(&bob_invoice, TO_BOB);
    let vsize = dry_run_vsize(&mut sender, &asset_id, vec![to_bob.clone()]);
    let quote = api.quote(&asset_id, vsize);
    let limit = |name: &str| accepted[name].as_str().unwrap().parse::<u64>().unwrap();
    assert!((limit("min_fee_amount")..=limit("max_fee_amount")).contains(&quote.fee_amount));
    // what a wallet works out without a quote is what the quote asks for
    let number = |v: &Value| v.as_str().unwrap().parse::<u64>().unwrap();
    let terms = &assets["result"];
    let price = &accepted["units_per_sat"];
    let sats = (vsize + number(&terms["child_vsize"])) * number(&terms["fee_rate"]);
    let estimate = (sats * number(&price["numerator"])).div_ceil(number(&price["denominator"]));
    assert_eq!(estimate, quote.fee_amount);
    assert_eq!(
        api.status(&quote),
        json!({"state": "quoted", "released": false})
    );

    let txid = sender.send(&asset_id, vec![to_bob, sponsor_recipient(&quote).unwrap()]);
    // the recipient hasn't accepted yet
    assert_eq!(
        api.wait_until(&quote, "acked", || {}),
        json!({"state": "acked", "released": false, "txid": txid.to_string()})
    );
    let submitted = api.wait_until(&quote, "submitted", || bob.refresh());
    assert_eq!(submitted["txid"], txid.to_string());
    assert_eq!(submitted["fee_rate"], "2");
    assert_eq!(submitted["confirmations"], "0");
    let child: Txid = submitted["child_txid"].as_str().unwrap().parse().unwrap();
    assert!(in_mempool(&child));

    mine(1);
    let settled = api.wait_until(&quote, "settled", || {});
    assert_eq!(
        settled,
        json!({
            "state": "settled",
            "released": true,
            "txid": txid.to_string(),
            "child_txid": child.to_string(),
            "fee_rate": "2",
            "confirmations": "1",
        })
    );
}

#[test]
fn api_accepts_quotes_once_a_deposit_confirms() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    let address = w.sponsor.pool().address().to_string();
    let api = Api::serve(w.sponsor, 1);
    let accepting = || api.call("server.info", json!({}))["result"]["accepting_quotes"] == true;
    assert!(!accepting());
    // which the pool then splits
    send_btc(&address, 0.00045);
    mine(1);
    wait_for("split", || {
        node().call("getrawmempool", json!([])).unwrap() != json!([])
    });
    assert!(!accepting());
    mine(1);
    wait_for("quotes accepted", accepting);
    api.quote(&w.asset_id, 300);
}

#[test]
fn underpaid_send_is_reported_by_the_api() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let w = world();
    let (mut sender, asset_id, api) = (w.sender, w.asset_id, Api::serve(w.sponsor, 3_600));
    let quote = api.quote(&asset_id, 300);
    let mut underpaid = sponsor_recipient(&quote).unwrap();
    underpaid.assignment = Assignment::Fungible(quote.fee_amount - 1);
    sender.send(
        &asset_id,
        vec![blind_recipient(&w.bob_invoice, TO_BOB), underpaid],
    );
    // the next regular pass is an hour away
    let nacked = api.wait_until(&quote, "nacked", || {
        let notified = api.call("transfer.notify", json!({"quote_id": quote.quote_id}));
        assert_eq!(notified["result"], true);
    });
    assert!(nacked["reason"].is_string(), "{nacked}");
}

#[test]
fn api_quotes_no_more_than_the_pool_can_fund() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let w = world();
    let api = Api::serve(w.sponsor, 3_600);
    // one coin each, since a quote reserves none until the release
    let quotes: Vec<Quote> = (0..3).map(|_| api.quote(&w.asset_id, 300)).collect();
    let params = json!({"asset_id": w.asset_id, "vsize": "300"});
    let reply = api.create(params.clone());
    assert_eq!(reply["error"]["code"], -1100, "{reply}");

    // a quote given back frees its coin
    let cancelled = api.call("quote.cancel", json!({"quote_id": quotes[0].quote_id}));
    assert_eq!(cancelled["result"], true, "{cancelled}");
    let reply = api.create(params);
    assert!(reply["result"]["quote_id"].is_string(), "{reply}");
}

#[test]
fn api_refuses_an_invalid_topup_as_invalid_without_coins_too() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world_with_empty_pool(node());
    let (topup, _) = topup_request(&mut w.sender);
    let api = Api::serve(w.sponsor, 3_600);
    let params = json!({
        "asset_id": w.asset_id,
        "vsize": "300",
        "topup_sats": "1000000",
        "topup_address": topup.address,
    });
    let reply = api.create(params);
    assert_eq!(reply["error"]["code"], -1200, "{reply}");
    assert_eq!(
        reply["error"]["data"]["fields"],
        json!(["topup_sats"]),
        "{reply}"
    );
}

#[test]
fn proof_of_work_rises_as_slots_run_low() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world();
    let mut quotes = vec![];
    while let Ok(quote) = w.sponsor.quote(&w.asset_id, 300) {
        quotes.push(quote);
    }
    w.sponsor.cancel(&quotes[0].quote_id).unwrap();
    // a coin for each open quote and one more, or the API refuses at once
    let address = w.sponsor.pool().address().to_string();
    for _ in 0..quotes.len() {
        send_btc(&address, 0.001);
    }
    mine(1);
    let api = Api::serve(w.sponsor, 3_600);
    let info = api.call("server.info", json!({}))["result"].clone();
    let difficulty: u32 = info["pow_difficulty"].as_str().unwrap().parse().unwrap();
    assert!(difficulty > 0, "{info}");
    assert_eq!(info["max_pow_difficulty"], "20");

    let client_ref = "0123456789abcdef0123456789abcdef";
    let weak = (0..)
        .map(|n| Proof {
            timestamp: now(),
            nonce: n.to_string(),
        })
        .find(|p| p.zero_bits(client_ref) < difficulty)
        .unwrap();
    let mut params = json!({
        "asset_id": w.asset_id,
        "vsize": "300",
        "client_ref": client_ref,
        "pow_timestamp": weak.timestamp.to_string(),
        "pow_nonce": weak.nonce,
    });
    let reply = api.call("quote.create", params.clone());
    assert_eq!(reply["error"]["code"], -1105, "{reply}");
    assert_eq!(
        reply["error"]["data"]["pow_difficulty"],
        difficulty.to_string()
    );

    let proof = Proof::solve(client_ref, now(), difficulty);
    params["pow_timestamp"] = json!(proof.timestamp.to_string());
    params["pow_nonce"] = json!(proof.nonce);
    let reply = api.call("quote.create", params.clone());
    let quote_id = reply["result"]["quote_id"].clone();
    assert!(quote_id.is_string(), "{reply}");
    // a repeat gets it back without a new proof, even with no slot left
    params["pow_nonce"] = json!(weak.nonce);
    let reply = api.call("quote.create", params);
    assert_eq!(reply["result"]["quote_id"], quote_id, "{reply}");
}

#[test]
fn proof_of_work_rises_as_coins_run_low() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    // 3 coins of the 4 the pool aims for, and plenty of UTXO slots
    let mut w = world();
    w.sponsor.quote(&w.asset_id, 300).unwrap();
    assert_eq!(w.sponsor.free_coins(), (2, 4));
    w.sponsor.quote(&w.asset_id, 300).unwrap();
    assert_eq!(w.sponsor.free_coins(), (1, 4));
    let api = Api::serve(w.sponsor, 3_600);
    let client_ref = "0123456789abcdef0123456789abcdef";
    let none = (0..)
        .map(|n| Proof {
            timestamp: now(),
            nonce: n.to_string(),
        })
        .find(|p| p.zero_bits(client_ref) == 0)
        .unwrap();
    let params = json!({
        "asset_id": w.asset_id,
        "vsize": "300",
        "client_ref": client_ref,
        "pow_timestamp": none.timestamp.to_string(),
        "pow_nonce": none.nonce,
    });
    let reply = api.call("quote.create", params);
    assert_eq!(reply["error"]["code"], -1105, "{reply}");
}

#[test]
fn api_refuses_quotes_while_the_node_is_down() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let unreachable = BitcoindRpc::new("http://127.0.0.1:1", "user", "password");
    let w = world_with_empty_pool(unreachable);
    let api = Api::serve(w.sponsor, 3_600);
    let info = api.call("server.info", json!({}));
    assert_eq!(info["result"]["accepting_quotes"], false);
    let quote = |asset_id: &str, vsize: &str| {
        let params = json!({"asset_id": asset_id, "vsize": vsize});
        api.create(params)["error"]["code"].clone()
    };
    assert_eq!(quote(&w.asset_id, "300"), -1100);
    // requests that we would never accept say so all the same
    assert_eq!(quote("rgb:other", "300"), -1101);
    assert_eq!(quote(&w.asset_id, "1001"), -1102);

    let status = |request: Result<ureq::Response, ureq::Error>| match request {
        Err(ureq::Error::Status(status, _)) => status,
        other => panic!("{other:?}"),
    };
    let post = || ureq::post(&api.url);
    assert_eq!(status(ureq::get(&api.url).call()), 405);
    assert_eq!(status(post().send_string("{}")), 415);
    let json = post().set("Content-Type", "application/json");
    assert_eq!(status(json.send_string(&" ".repeat(20_000))), 413);
}

/// The program, killed when dropped.
struct Program(Child);

impl Program {
    /// Start it and return what it prints on stdout up to its addresses: the pool's and the RGB
    /// wallet's. Its log goes to the file `log`.
    fn start(settings: &Path, log: &Path) -> (Self, [String; 2]) {
        let log = File::options().create(true).append(true).open(log).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_rgb-fee-sponsor"))
            .arg(settings)
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let addresses = ["Pool address", "RGB wallet address"].map(|name| {
            let line = lines.next().expect("started").unwrap();
            assert!(line.starts_with(name), "{line}");
            let (_, address) = line.rsplit_once(": ").unwrap();
            address.to_string()
        });
        (Self(child), addresses)
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn program_carries_on_after_it_is_killed() {
    let _chain = CHAIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut sender = Party::funded();
    let asset = sender
        .wallet
        .issue_asset_nia("USDT".into(), "Tether".into(), 0, vec![ISSUED]);
    let asset_id = asset.unwrap().asset_id;
    let dir = TempDir::new().unwrap();
    let at = |name: &str| dir.path().join(name);
    let contracts = dir.path().to_string_lossy().into_owned();
    let contract = sender.wallet.export_contract(asset_id.clone(), contracts);

    // the example settings, plus the asset
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap().to_string();
    drop(free);
    let data = at("data");
    let settings = include_str!("../settings.example.toml")
        .replace("\"data\"", &format!("{data:?}"))
        .replace("127.0.0.1:3200", &address);
    let asset = format!(
        "[[assets]]\nasset_id = {asset_id:?}\ncontract = {:?}\n",
        contract.unwrap()
    );
    let settings = format!("{settings}{asset}");
    std::fs::write(at("settings.toml"), settings).unwrap();
    let start = || Program::start(&at("settings.toml"), &at("log"));

    // the first start makes the wallets, the second one the RGB wallet's UTXOs
    let (program, addresses) = start();
    let api = Api {
        url: format!("http://{address}/json-rpc"),
        _rt: tokio::runtime::Runtime::new().unwrap(),
    };
    let serving = || {
        ureq::get(&api.url)
            .call()
            .is_err_and(|e| e.kind() == ureq::ErrorKind::HTTP)
    };
    wait_for("serving", serving);
    drop(program);
    for address in &addresses {
        send_btc(address, 0.01);
    }
    mine(1);
    let accepting =
        || serving() && api.call("server.info", json!({}))["result"]["accepting_quotes"] == true;
    // the indexer may need a moment to see the block
    let mut program = None;
    wait_for("UTXOs made", || {
        drop(program.take());
        let (started, again) = start();
        assert_eq!(again[0], addresses[0]);
        program = Some(started);
        wait_for("serving", serving);
        let log = std::fs::read_to_string(at("log")).unwrap();
        log.contains("created 5 UTXOs")
    });
    // and the pool splits its coin
    mine(1);
    wait_for("accepting quotes", || {
        mine(1);
        sleep(Duration::from_secs(1));
        accepting()
    });

    // killed while a payment is on its way, then started again
    let quote = api.quote(&asset_id, 300);
    let to_sponsor = sponsor_recipient(&quote).unwrap();
    let txid = sender.send(&asset_id, vec![to_sponsor]);
    drop(program);
    let (mut program, _) = start();
    wait_for("serving", serving);
    let notify = || drop(api.call("transfer.notify", json!({"quote_id": quote.quote_id})));
    let submitted = api.wait_until(&quote, "submitted", notify);
    assert_eq!(submitted["txid"], txid.to_string());
    mine(1);

    // stopped in an orderly way
    let pid = program.0.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    assert!(program.0.wait().unwrap().success());
    let (_program, _) = start();
    wait_for("serving", serving);
    api.wait_until(&quote, "settled", || {});

    let file = data.join("mnemonic");
    let mode = file.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let mnemonic = std::fs::read_to_string(&file).unwrap();
    let log = std::fs::read_to_string(at("log")).unwrap();
    assert!(!log.contains(mnemonic.trim()) && !log.contains("default_password"));

    // lost keys aren't replaced by new ones, even if the database is lost too
    drop(_program);
    for lost in [&file, &data.join("fee-sponsor.db")] {
        std::fs::remove_file(lost).unwrap();
        let refused = Command::new(env!("CARGO_BIN_EXE_rgb-fee-sponsor"))
            .arg(at("settings.toml"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let mut refused = Program(refused.unwrap());
        wait_for("refused to start", || {
            assert!(!file.exists());
            let status = refused.0.try_wait().unwrap();
            status.is_some_and(|s| !s.success())
        });
    }
}
