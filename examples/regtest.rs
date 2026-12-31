//! Starts the Fee Sponsor and its API on regtest, does one sponsored send through it, then keeps
//! serving. Start the stack with `./regtest.sh start` first. Nothing is kept between runs.

use std::{
    collections::HashMap,
    str::FromStr,
    thread::sleep,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rgb_fee_sponsor::{
    Quote, SUBMIT_WINDOW_SECS, Service, Sponsor, Store, api,
    client::{estimate_parent_vsize, sponsor_recipient},
    fee_wallet::FeeWallet,
    pool::{Pool, Target},
    pow::Proof,
    pricing::Pricing,
    rpc::BitcoindRpc,
    service::Config,
};
use rgb_lib::{
    AssetSchema, Assignment, BitcoinNetwork, Encryption, ReceiveAmountPolicy,
    bitcoin::{Amount, Network, Psbt},
    keys::{WitnessVersion, generate_keys},
    wallet::{
        DatabaseType, IndexerConfig, Invoice, Online, OnlineOptions, Recipient,
        RgbWalletOpsOffline, RgbWalletOpsOnline, SinglesigKeys, Wallet, WalletData,
    },
};
use serde_json::{Value, json};
use tempfile::TempDir;

const BITCOIND: &str = "http://127.0.0.1:28443";
const ELECTRUM: &str = "tcp://127.0.0.1:60001";
const PROXY: &str = "rpc://127.0.0.1:3100/json-rpc";
const API: &str = "127.0.0.1:3200";
const AMOUNT: u64 = 1_000;

fn bitcoind(path: &str) -> BitcoindRpc {
    BitcoindRpc::new(&format!("{BITCOIND}{path}"), "user", "default_password")
}

fn mine() {
    let miner = bitcoind("/wallet/miner");
    let address = miner.call("getnewaddress", json!([])).unwrap();
    miner
        .call("generatetoaddress", json!([1, address]))
        .unwrap();
}

fn send_btc(address: &str, btc: f64) {
    let miner = bitcoind("/wallet/miner");
    miner.call("sendtoaddress", json!([address, btc])).unwrap();
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap().as_secs()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed().as_secs() < 120, "timed out: {what}");
        sleep(Duration::from_millis(500));
    }
}

/// An RGB wallet with a few confirmed UTXOs.
fn funded_wallet(dir: &TempDir) -> (Wallet, Online) {
    let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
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
    let mut wallet = Wallet::new(data, SinglesigKeys::from_keys(&keys, None)).unwrap();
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
    send_btc(&wallet.get_address().unwrap(), 1.0);
    mine();
    wait_for("UTXOs created", || {
        wallet
            .create_utxos(online, false, Some(5), None, 2, false)
            .is_ok()
    });
    mine();
    wait_for("UTXOs confirmed", || {
        let _ = wallet.refresh(online, None, vec![], false);
        let unspents = wallet.list_unspents(Some(online), false, false).unwrap();
        let mut colorable = unspents.iter().filter(|u| u.utxo.colorable);
        colorable.all(|u| u.utxo.exists)
    });
    (wallet, online)
}

/// The Fee Sponsor, with a fixed fee rate and price, accepting one asset.
fn sponsor(dir: &TempDir, asset_id: &str, contract: &str) -> Sponsor {
    let (wallet, online) = funded_wallet(dir);
    let mut wallet = FeeWallet::new(wallet, online, vec![PROXY.to_string()]);
    wallet.accept_asset(asset_id, contract).unwrap();
    let pricing = Pricing {
        fee_rate: 2,
        max_fee_rate: 20,
        units_per_sat: (1, 1),
        max_parent_vsize: 1_000,
        max_topup_sats: 10_000,
    };
    let target = Target {
        coins: 4,
        coin_value: Amount::from_sat(25_000),
    };
    let seed = dir.path().to_string_lossy();
    let pool = Pool::from_seed(seed.as_bytes(), Network::Regtest, target);
    for _ in 0..4 {
        send_btc(&pool.address().to_string(), 0.00025);
    }
    mine();
    Sponsor::new(
        pricing,
        3_600,
        SUBMIT_WINDOW_SECS,
        wallet,
        pool,
        bitcoind(""),
        Store::in_memory().unwrap(),
    )
    .unwrap()
}

fn call(method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let reply = ureq::post(&format!("http://{API}/json-rpc")).send_json(request);
    let reply: Value = reply.unwrap().into_json().unwrap();
    assert!(reply["error"].is_null(), "{method}: {reply}");
    reply["result"].clone()
}

/// `params` with a `client_ref` and a proof of work at the current difficulty. A wallet picks a
/// random `client_ref` for each transfer, and keeps it to repeat a request whose reply is lost.
fn proved(mut params: Value, client_ref: &str) -> Value {
    let info = call("server.info", json!({}));
    let difficulty = info["pow_difficulty"].as_str().unwrap().parse().unwrap();
    let proof = Proof::solve(client_ref, now(), difficulty);
    let map = params.as_object_mut().unwrap();
    map.insert("client_ref".to_string(), json!(client_ref));
    map.insert(
        "pow_timestamp".to_string(),
        json!(proof.timestamp.to_string()),
    );
    map.insert("pow_nonce".to_string(), json!(proof.nonce));
    params
}

fn quote(asset_id: &str, vsize: u64) -> Quote {
    let params = json!({"asset_id": asset_id, "vsize": vsize.to_string()});
    let client_ref = format!("{:032x}", now());
    let result = call("quote.create", proved(params, &client_ref));
    let text = |name: &str| result[name].as_str().unwrap().to_string();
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

fn main() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(API))
        .unwrap_or_else(|e| panic!("can't serve at {API}, is the example already running? {e}"));
    println!("Setting up three funded wallets: sender, recipient and Fee Sponsor...");
    let dirs = [(); 4].map(|_| TempDir::new().unwrap());
    let [sender_dir, recipient_dir, sponsor_dir, contract_dir] = &dirs;
    let (mut sender, sender_online) = funded_wallet(sender_dir);
    let (mut recipient, recipient_online) = funded_wallet(recipient_dir);
    let asset = sender.issue_asset_nia("TEST".into(), "Test asset".into(), 0, vec![10_000]);
    let asset_id = asset.unwrap().asset_id;
    let contract_dir = contract_dir.path().to_string_lossy().into_owned();
    let contract = sender.export_contract(asset_id.clone(), contract_dir);
    let sponsor = sponsor(sponsor_dir, &asset_id, &contract.unwrap());

    let config = Config {
        poll: Duration::from_secs(2),
        ..Default::default()
    };
    let (service, _thread) = Service::start(sponsor, config);
    rt.spawn(async { axum::serve(listener, api::router(service)).await.unwrap() });
    println!("Fee Sponsor serving at http://{API}/json-rpc");
    wait_for("Fee Sponsor ready", || {
        call("server.info", json!({}))["accepting_quotes"] == true
    });

    // the sender builds the send without signing it, to find its size
    let invoice = recipient
        .blind_receive(
            Some(recipient_online),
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
    let to_recipient = Recipient {
        recipient_id: invoice.recipient_id,
        witness_data: None,
        assignment: Assignment::Fungible(AMOUNT),
        transport_endpoints: vec![PROXY.to_string()],
        public_key: Some(invoice.public_key),
        encryption: Encryption::Optional,
        expiration_timestamp: Some(invoice.expiration_timestamp),
    };
    let build = |sender: &mut Wallet, recipients: Vec<Recipient>, dry_run| {
        let recipients = HashMap::from([(asset_id.clone(), recipients)]);
        let proxy = Some(PROXY.to_string());
        let expiry = now() + 1_800;
        let begun = sender.send_begin(
            sender_online,
            recipients,
            false,
            0,
            1,
            expiry,
            proxy,
            dry_run,
        );
        begun.unwrap().psbt
    };
    let dry_run = build(&mut sender, vec![to_recipient.clone()], true);
    let vsize = estimate_parent_vsize(&Psbt::from_str(&dry_run).unwrap());
    let quote = quote(&asset_id, vsize);
    println!("Quote: {} units of the asset", quote.fee_amount);

    // then for real, with the Fee Sponsor as a second recipient
    let recipients = vec![to_recipient, sponsor_recipient(&quote).unwrap()];
    let psbt = build(&mut sender, recipients, false);
    let signed = sender.sign_psbt(psbt, None).unwrap();
    sender.send_end(sender_online, signed).unwrap();
    call("transfer.notify", json!({"quote_id": quote.quote_id}));
    println!("Sent {AMOUNT} units with a Bitcoin fee of 0. The transfer is now:");

    let mut last = Value::Null;
    wait_for("transfer settled", || {
        let _ = recipient.refresh(recipient_online, None, vec![], false);
        let status = call("transfer.status", json!({"quote_id": quote.quote_id}));
        if status["state"] != last {
            last = status["state"].clone();
            println!("  {status}");
            if last == "submitted" {
                mine();
            }
        }
        last == "settled"
    });

    println!("\nStill serving, until Ctrl-C. Try:\n");
    let example = |method: &str, params: Value| {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        println!(
            "curl -s http://{API}/json-rpc -H 'Content-Type: application/json' \\\n  -d '{request}'\n"
        );
    };
    example("server.info", json!({}));
    example("asset.list", json!({}));
    let params = json!({"asset_id": asset_id, "vsize": "240"});
    let client_ref = format!("{:032x}", now() + 1);
    example("quote.create", proved(params, &client_ref));
    example("transfer.status", json!({"quote_id": quote.quote_id}));
    loop {
        std::thread::park();
    }
}
