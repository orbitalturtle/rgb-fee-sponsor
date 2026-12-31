//! The Fee Sponsor as a program, configured by a settings file. Regtest only for now.

use std::{
    collections::HashMap,
    error::Error as StdError,
    fs,
    io::{ErrorKind, Write},
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
    thread::JoinHandle,
    time::Duration,
};

use rgb_fee_sponsor::{
    SUBMIT_WINDOW_SECS, Service, Sponsor, Topup, api, coin_value,
    fee_wallet::FeeWallet,
    pool::{Pool, Target},
    pow::POW_WINDOW_SECS,
    pricing::{MIN_PARENT_VSIZE, Pricing},
    rpc::BitcoindRpc,
    service::Config,
};
use rgb_lib::{
    AssetSchema, BitcoinNetwork,
    bitcoin::{Amount, Network, ScriptBuf},
    keys::{Keys, WitnessVersion, generate_keys, restore_keys},
    wallet::{DatabaseType, IndexerConfig, OnlineOptions, SinglesigKeys, Wallet, WalletData},
};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    net::TcpListener,
    signal::unix::{Signal, SignalKind, signal},
    time::sleep,
};

type Result<T> = std::result::Result<T, Box<dyn StdError>>;

// no `Debug`, so that the node's password can't end up in a log
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// the keys and the RGB wallet
    data_dir: PathBuf,
    #[serde(default = "default_listen")]
    listen: SocketAddr,
    /// Electrum server, for the RGB wallet
    indexer: String,
    /// RGB proxy
    proxy: String,
    bitcoind: Bitcoind,
    pricing: PricingSettings,
    pool: PoolSettings,
    /// assets accepted as payment
    #[serde(default)]
    assets: Vec<Asset>,
    /// UTXOs the RGB wallet aims for. Each has room for a few open quotes
    #[serde(default = "default_rgb_utxos")]
    rgb_utxos: u8,
    #[serde(default = "default_quote_ttl_secs")]
    quote_ttl_secs: u64,
    #[serde(default = "default_poll_secs")]
    poll_secs: u64,
    /// the proof of work quotes need once the UTXO slots run out, in leading zero bits
    #[serde(default = "default_max_pow_difficulty")]
    max_pow_difficulty: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bitcoind {
    url: String,
    user: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PricingSettings {
    fee_rate: u64,
    max_fee_rate: u64,
    units_per_sat: (u64, u64),
    max_parent_vsize: u64,
    #[serde(default)]
    max_topup_sats: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolSettings {
    coins: usize,
    coin_sats: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    asset_id: String,
    /// file with its contract
    contract: PathBuf,
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 3200))
}

fn default_rgb_utxos() -> u8 {
    5
}

/// An hour less than the time we have to submit a package.
const MAX_QUOTE_TTL_SECS: u64 = SUBMIT_WINDOW_SECS - 3_600;

/// Long enough for a send that may take an hour, rgb-lib's default, to expire first.
fn default_quote_ttl_secs() -> u64 {
    7_200
}

fn default_poll_secs() -> u64 {
    10
}

fn default_max_pow_difficulty() -> u32 {
    Config::default().max_pow_difficulty
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [settings] = &args[..] else {
        eprintln!("usage: rgb-fee-sponsor <settings.toml>");
        return ExitCode::FAILURE;
    };
    match run(Path::new(settings)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(path: &Path) -> Result<()> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // only the message, since the whole error quotes the line, with the password if it is that one
    let settings: Settings = toml::from_str(&text)
        .map_err(|e: toml::de::Error| format!("{}: {}", path.display(), e.message()))?;

    let rt = tokio::runtime::Runtime::new()?;
    let listener = rt
        .block_on(TcpListener::bind(settings.listen))
        .map_err(|e| format!("can't serve at {}: {e}", settings.listen))?;
    let config = Config {
        poll: Duration::from_secs(settings.poll_secs),
        max_pow_difficulty: settings.max_pow_difficulty,
        ..Default::default()
    };
    let sponsor = sponsor(&settings)?;
    // from here on, for the whole run: they replace the default handling, which stops us at once,
    // as it should while we start
    let (mut interrupt, mut terminate) = {
        let _entered = rt.enter();
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };
    let (service, thread) = Service::start(sponsor, config);
    log::info!("serving at http://{}/json-rpc", settings.listen);
    let signals = (&mut interrupt, &mut terminate);
    // even if serving fails, the sponsor finishes its pass
    let served = rt.block_on(serve(listener, service.clone(), &thread, signals));
    log::info!("stopping after the current pass, which can take minutes: again to stop now");
    rt.spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        log::warn!("stopping now");
        std::process::exit(130);
    });
    service.stop();
    thread.join().map_err(|_| "the sponsor failed")?;
    served?;
    drop(rt);
    Ok(())
}

/// Serve the API until Ctrl-C or SIGTERM, or until the sponsor is gone.
async fn serve(
    listener: TcpListener,
    service: Service,
    sponsor: &JoinHandle<Sponsor>,
    (interrupt, terminate): (&mut Signal, &mut Signal),
) -> Result<()> {
    tokio::select! {
        served = axum::serve(listener, api::router(service)) => served?,
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
        _ = async { while !sponsor.is_finished() { sleep(Duration::from_secs(1)).await } } => {}
    }
    Ok(())
}

fn sponsor(settings: &Settings) -> Result<Sponsor> {
    let pricing = &settings.pricing;
    if pricing.units_per_sat.0 == 0 || pricing.units_per_sat.1 == 0 {
        return Err("units_per_sat is a fraction of two numbers above 0".into());
    }
    if pricing.fee_rate == 0 || pricing.fee_rate > pricing.max_fee_rate {
        return Err("fee_rate must be at least 1 and at most max_fee_rate".into());
    }
    if pricing.max_parent_vsize < MIN_PARENT_VSIZE {
        return Err(format!("max_parent_vsize must be at least {MIN_PARENT_VSIZE}").into());
    }
    // enough for the largest parent and top-up at the highest fee rate, as quoted
    let largest_topup = Topup {
        sats: pricing.max_topup_sats,
        script_pubkey: ScriptBuf::new(),
    };
    let topup = (pricing.max_topup_sats > 0).then_some(&largest_topup);
    let needed = coin_value(pricing.max_fee_rate, pricing.max_parent_vsize, topup);
    if settings.pool.coins == 0 || settings.pool.coin_sats < needed.to_sat() {
        return Err(format!(
            "the pool needs coins of at least {} sats, for max_parent_vsize at max_fee_rate",
            needed.to_sat()
        )
        .into());
    }
    if settings.poll_secs == 0 {
        return Err("poll_secs must be at least 1".into());
    }
    // a quote paid at the last moment still needs time to be acked, released and submitted, and it
    // must outlive a proof of work, or one proof would buy a quote after another. A proof is good
    // from POW_WINDOW_SECS before its timestamp to POW_WINDOW_SECS after
    let min_ttl = 2 * POW_WINDOW_SECS;
    if !(min_ttl..=MAX_QUOTE_TTL_SECS).contains(&settings.quote_ttl_secs) {
        return Err(
            format!("quote_ttl_secs must be between {min_ttl} and {MAX_QUOTE_TTL_SECS}").into(),
        );
    }
    let node = &settings.bitcoind;
    let node = BitcoindRpc::new(&node.url, &node.user, &node.password);
    if node.call("getblockchaininfo", json!([]))?["chain"] != "regtest" {
        return Err("only regtest is supported for now".into());
    }

    fs::create_dir_all(&settings.data_dir)?;
    // no new keys for a directory that has a wallet already
    let used = fs::read_dir(&settings.data_dir)?.next().is_some();
    let keys = keys(&settings.data_dir.join("mnemonic"), used)?;
    let pool = Pool::from_seed(
        format!("{} pool", keys.mnemonic).as_bytes(),
        Network::Regtest,
        Target {
            coins: settings.pool.coins,
            coin_value: Amount::from_sat(settings.pool.coin_sats),
        },
    );
    println!(
        "Pool address (send BTC here to pay the fees): {}",
        pool.address()
    );

    let mut sponsor = Sponsor::new(
        Pricing {
            fee_rate: pricing.fee_rate,
            max_fee_rate: pricing.max_fee_rate,
            units_per_sat: pricing.units_per_sat,
            max_parent_vsize: pricing.max_parent_vsize,
            max_topup_sats: pricing.max_topup_sats,
        },
        settings.quote_ttl_secs,
        SUBMIT_WINDOW_SECS,
        fee_wallet(settings, &keys)?,
        pool,
        node,
    );
    // a payment to an invoice without a quote would be taken, and nothing submitted, so we don't
    // start while one can still be paid
    let withdrawn = sponsor
        .withdraw_unknown_invoices()
        .map_err(|e| format!("withdrawing invoices without a quote: {e}"))?;
    if withdrawn > 0 {
        log::info!("withdrew {withdrawn} invoices without a quote");
    }
    Ok(sponsor)
}

/// The keys of both wallets, from the mnemonic in the file at `path`. Makes new ones at the first
/// start.
fn keys(path: &Path, used: bool) -> Result<Keys> {
    match fs::read_to_string(path) {
        Ok(mnemonic) => {
            let mnemonic = mnemonic.trim().to_string();
            let keys = restore_keys(BitcoinNetwork::Regtest, mnemonic, WitnessVersion::Taproot);
            Ok(keys.map_err(|_| format!("{}: not a mnemonic", path.display()))?)
        }
        Err(e) if e.kind() == ErrorKind::NotFound && !used => {
            let keys = generate_keys(BitcoinNetwork::Regtest, WitnessVersion::Taproot);
            let mut file = fs::File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            writeln!(file, "{}", keys.mnemonic)?;
            file.sync_all()?;
            log::info!("made new keys: back up {}", path.display());
            Ok(keys)
        }
        Err(e) => Err(format!("{}: {e}", path.display()).into()),
    }
}

fn fee_wallet(settings: &Settings, keys: &Keys) -> Result<FeeWallet> {
    let data = WalletData {
        data_dir: settings.data_dir.to_string_lossy().into_owned(),
        bitcoin_network: BitcoinNetwork::Regtest,
        database_type: DatabaseType::Sqlite,
        max_allocations_per_utxo: 5,
        supported_schemas: vec![AssetSchema::Nia],
        allow_reckless_schemas: false,
        address_reuse_vanilla: false,
        address_reuse_colored_auto: false,
    };
    // fails if another instance uses it
    let mut wallet = Wallet::new(data, SinglesigKeys::from_keys(keys, None))?;
    let online = wallet.go_online(OnlineOptions {
        indexer_config: IndexerConfig::Electrum {
            url: settings.indexer.clone(),
        },
        skip_consistency_check: false,
        vanilla_sync_lookback: 20,
        failed_witness_receive_grace_secs: 0,
        proxy_auth_keys: HashMap::new(),
        evm_chains: HashMap::new(),
    })?;
    println!(
        "RGB wallet address (send a little BTC here for the UTXOs that receive payments): {}",
        wallet.get_address()?
    );
    let (utxos, fee_rate) = (Some(settings.rgb_utxos), settings.pricing.fee_rate);
    match wallet.create_utxos(online, true, utxos, None, fee_rate, false) {
        Ok(n) => log::info!("created {n} UTXOs for the RGB wallet"),
        Err(rgb_lib::Error::AllocationsAlreadyAvailable) => {}
        Err(rgb_lib::Error::InsufficientBitcoins { .. }) => {
            log::warn!("no funds for the RGB wallet's UTXOs: send it BTC, then start again");
        }
        Err(e) => return Err(e.into()),
    }
    let mut wallet = FeeWallet::new(wallet, online, vec![settings.proxy.clone()]);
    for asset in &settings.assets {
        wallet.accept_asset(&asset.asset_id, &asset.contract.to_string_lossy())?;
    }
    Ok(wallet)
}
