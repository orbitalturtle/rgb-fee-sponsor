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
    SUBMIT_WINDOW_SECS, Service, Sponsor, api,
    fee_wallet::FeeWallet,
    pool::{Pool, Target},
    pricing::Pricing,
    rpc::BitcoindRpc,
    service::Config,
};
use rgb_lib::{
    AssetSchema, BitcoinNetwork,
    bitcoin::{Amount, Network},
    keys::{Keys, WitnessVersion, generate_keys, restore_keys},
    wallet::{DatabaseType, IndexerConfig, OnlineOptions, SinglesigKeys, Wallet, WalletData},
};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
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

fn default_quote_ttl_secs() -> u64 {
    3_600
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
    let (service, thread) = Service::start(sponsor(&settings)?, config);
    log::info!("serving at http://{}/json-rpc", settings.listen);
    rt.block_on(serve(listener, service, &thread))?;
    // open transfers aren't kept over a restart yet
    log::info!("stopping after the current pass");
    drop(rt);
    thread.join().map_err(|_| "the sponsor failed")?;
    Ok(())
}

/// Serve the API until Ctrl-C or SIGTERM, or until the sponsor is gone.
async fn serve(
    listener: TcpListener,
    service: Service,
    sponsor: &JoinHandle<Sponsor>,
) -> Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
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
    if pricing.units_per_sat.1 == 0 {
        return Err("units_per_sat is a fraction: its second number can't be 0".into());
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
    println!("Pool address: {}", pool.address());

    Ok(Sponsor::new(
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
    ))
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
    println!("RGB wallet address: {}", wallet.get_address()?);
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
