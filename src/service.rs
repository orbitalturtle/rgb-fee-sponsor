//! Runs the Fee Sponsor on a thread of its own and lets the API talk to it.
//!
//! A pass over the transfers can take long, so requests never wait for one if they can help it:
//! everything but a new quote is answered from what the last pass published.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rgb_lib::bitcoin::Network;
use tokio::{sync::oneshot, time::timeout};

use crate::{
    Error, Quote, QuoteRequest, Report, Sponsor,
    pow::{self, Proof},
    pricing::{MIN_PARENT_VSIZE, Pricing},
    sponsor::now,
};

/// Requests that can wait for the sponsor.
const MAX_WAITING: usize = 32;

/// How long a quote request waits for the sponsor.
const QUOTE_TIMEOUT: Duration = Duration::from_secs(30);

/// The least time between two passes, however often wallets notify.
const MIN_PAUSE: Duration = Duration::from_secs(1);

/// How long to accept no quotes after one failed for a reason of our own.
const RETRY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// time between two passes over the transfers
    pub poll: Duration,
    /// time between two looks at the pool's coins. Each reads the node's whole UTXO set, which
    /// holds up quotes and passes
    pub refill: Duration,
    /// how long finished transfers can still be looked up, in seconds. Afterwards they are only in
    /// the database
    pub keep_secs: u64,
    /// the proof of work quotes need once the UTXO slots run out, in leading zero bits. 0 needs
    /// none
    pub max_pow_difficulty: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(10),
            refill: Duration::from_secs(600),
            keep_secs: 7 * 24 * 3600,
            max_pow_difficulty: 20,
        }
    }
}

/// An asset accepted as payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub asset_id: String,
    /// the lowest and highest fee at the current fee rate
    pub min_fee_amount: u64,
    pub max_fee_amount: u64,
}

/// What a wallet has to plan with. Only the fee rate changes while the sponsor runs.
#[derive(Debug, Clone, Copy)]
pub struct Terms {
    pub network: Network,
    pub pricing: Pricing,
    pub quote_ttl_secs: u64,
    /// see [`Config::keep_secs`]
    pub keep_secs: u64,
    /// see [`Config::max_pow_difficulty`]
    pub max_pow_difficulty: u32,
}

impl Terms {
    fn new(sponsor: &Sponsor, config: &Config) -> Self {
        Self {
            network: sponsor.network(),
            pricing: *sponsor.pricing(),
            quote_ttl_secs: sponsor.quote_ttl_secs(),
            keep_secs: config.keep_secs,
            max_pow_difficulty: config.max_pow_difficulty,
        }
    }
}

/// Why there is no quote.
#[derive(Debug)]
pub enum QuoteError {
    Refused(Error),
    /// too many requests are waiting
    Busy,
    /// the sponsor didn't answer in time, or has stopped
    Unavailable,
}

enum Command {
    Quote {
        request: QuoteRequest,
        /// checked unless the request is a repeat
        proof: Proof,
        reply: oneshot::Sender<Result<Quote, Error>>,
    },
    Cancel {
        quote_id: String,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Notify,
    Stop,
}

/// What the sponsor last published.
struct Published {
    accepting_quotes: bool,
    /// see [`pow::difficulty`]
    pow_difficulty: u32,
    terms: Terms,
    /// empty until the first pass
    assets: Vec<Asset>,
    reports: HashMap<String, Report>,
    /// those of the quotes a repeat may get: they need no proof of work
    client_refs: HashSet<String>,
}

impl Published {
    fn new(terms: Terms) -> Self {
        Self {
            accepting_quotes: false,
            pow_difficulty: terms.max_pow_difficulty,
            terms,
            assets: vec![],
            reports: HashMap::new(),
            client_refs: HashSet::new(),
        }
    }
}

struct Shared {
    published: RwLock<Published>,
    /// a notification is waiting: one is enough
    notified: AtomicBool,
    /// see [`Service::stop`]
    stopping: AtomicBool,
}

/// A handle to the running sponsor. It stops once every handle is dropped.
#[derive(Clone)]
pub struct Service {
    commands: SyncSender<Command>,
    shared: Arc<Shared>,
}

impl Service {
    /// Run the sponsor. The thread gives it back once it stops.
    pub fn start(mut sponsor: Sponsor, config: Config) -> (Self, JoinHandle<Sponsor>) {
        // wallets may ask about their transfers before the first pass is done, which can take
        // minutes
        sponsor.forget_finished(config.keep_secs);
        let (service, commands) = Self::new(Published {
            reports: sponsor.reports(),
            client_refs: sponsor.client_refs(),
            ..Published::new(Terms::new(&sponsor, &config))
        });
        let shared = service.shared.clone();
        let thread = thread::spawn(move || run(sponsor, config, &commands, &shared));
        (service, thread)
    }

    fn new(published: Published) -> (Self, Receiver<Command>) {
        let (commands, received) = sync_channel(MAX_WAITING);
        let shared = Arc::new(Shared {
            published: RwLock::new(published),
            notified: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
        });
        (Self { commands, shared }, received)
    }

    /// Whether a quote request can succeed. One for a large parent may still be refused, for lack of
    /// a coin that large.
    pub fn accepting_quotes(&self) -> bool {
        self.shared.published.read().expect("lock").accepting_quotes
    }

    /// The proof of work a new quote needs now.
    pub fn pow_difficulty(&self) -> u32 {
        self.shared.published.read().expect("lock").pow_difficulty
    }

    pub fn terms(&self) -> Terms {
        self.shared.published.read().expect("lock").terms
    }

    /// The accepted assets, and the terms their fees are for.
    pub fn assets(&self) -> (Vec<Asset>, Terms) {
        let published = self.shared.published.read().expect("lock");
        (published.assets.clone(), published.terms)
    }

    /// Where a transfer is. `None` if we don't know the quote.
    pub fn report(&self, quote_id: &str) -> Option<Report> {
        let published = self.shared.published.read().expect("lock");
        published.reports.get(quote_id).cloned()
    }

    /// Stop the sponsor once its current pass is done, even while other handles are left, e.g. in
    /// connections the API still keeps open.
    pub fn stop(&self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        if let Ok(mut published) = self.shared.published.write() {
            published.accepting_quotes = false;
        }
        // to wake it up, unless the queue is full, when it sees the flag after the next command
        let _ = self.commands.try_send(Command::Stop);
    }

    /// Start the next pass early, since the payment for a quote has been posted. Returns whether we
    /// know the quote.
    pub fn notify(&self, quote_id: &str) -> bool {
        let Some(report) = self.report(quote_id) else {
            return false;
        };
        let waiting = matches!(report.state, "quoted" | "received" | "acked" | "released");
        if waiting && !self.shared.notified.swap(true, Ordering::SeqCst) {
            // if the queue is full, the next pass is the regular one
            if self.commands.try_send(Command::Notify).is_err() {
                self.shared.notified.store(false, Ordering::SeqCst);
            }
        }
        true
    }

    pub async fn quote(&self, request: QuoteRequest, proof: Proof) -> Result<Quote, QuoteError> {
        // before it takes a place in the queue. The sponsor checks again, against the difficulty
        // as it is then
        {
            let published = self.shared.published.read().expect("lock");
            let client_ref = request.client_ref.as_deref().unwrap_or_default();
            let difficulty = published.pow_difficulty;
            if !published.client_refs.contains(client_ref)
                && !proof.meets(client_ref, difficulty, now())
            {
                return Err(QuoteError::Refused(Error::InvalidPow { difficulty }));
            }
        }
        let (reply, answer) = oneshot::channel();
        let command = Command::Quote {
            request,
            proof,
            reply,
        };
        self.ask(command, answer).await
    }

    /// Give back a quote that won't be paid, see [`Sponsor::cancel`].
    pub async fn cancel(&self, quote_id: &str) -> Result<(), QuoteError> {
        let (reply, answer) = oneshot::channel();
        let quote_id = quote_id.to_string();
        self.ask(Command::Cancel { quote_id, reply }, answer).await
    }

    async fn ask<T>(
        &self,
        command: Command,
        answer: oneshot::Receiver<Result<T, Error>>,
    ) -> Result<T, QuoteError> {
        self.commands.try_send(command).map_err(|e| match e {
            TrySendError::Full(_) => QuoteError::Busy,
            TrySendError::Disconnected(_) => QuoteError::Unavailable,
        })?;
        match timeout(QUOTE_TIMEOUT, answer).await {
            Ok(Ok(answered)) => answered.map_err(QuoteError::Refused),
            Ok(Err(_)) | Err(_) => Err(QuoteError::Unavailable),
        }
    }
}

/// Accept no more quotes once the thread ends, even by a panic.
struct Closing<'a>(&'a Shared);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        if let Ok(mut published) = self.0.published.write() {
            published.accepting_quotes = false;
        }
    }
}

fn run(
    mut sponsor: Sponsor,
    config: Config,
    commands: &Receiver<Command>,
    shared: &Shared,
) -> Sponsor {
    let _closing = Closing(shared);
    let mut next_refill = Instant::now();
    let mut out_of_coins = false;
    let mut next_pass = Instant::now();
    let mut last_pass = Instant::now();
    // when we last couldn't quote, e.g. because the RGB wallet has no UTXO slot free
    let mut last_trouble: Option<Instant> = None;
    loop {
        if shared.stopping.load(Ordering::SeqCst) {
            return sponsor;
        }
        if Instant::now() >= next_pass {
            // while a split waits for a block this is quick, and its coins are needed soon
            let splitting = sponsor.pool().is_splitting();
            // new coins may have confirmed since the last listing
            let early = out_of_coins && sponsor.pool().can_list();
            if splitting || early || Instant::now() >= next_refill {
                match sponsor.refill_pool() {
                    Ok(Some(txid)) => {
                        log::info!(
                            "splitting the pool's coins in {txid}: they count once it confirms"
                        )
                    }
                    Ok(None) => {}
                    Err(e) => log::warn!("refilling the pool: {e}"),
                }
                next_refill = Instant::now() + config.refill;
            }
            // a payment posted from here on may be missed by this pass
            shared.notified.store(false, Ordering::SeqCst);
            let passed = sponsor.tick();
            match &passed {
                Ok(errors) => {
                    for (id, e) in errors {
                        log::warn!("transfer {id}: {e}");
                    }
                }
                Err(e) => log::error!("no pass over the transfers: {e}"),
            }
            sponsor.forget_finished(config.keep_secs);
            let ready = sponsor.check_ready(MIN_PARENT_VSIZE, None);
            if let Err(e) = &ready {
                log::warn!("accepting no quotes: {e}");
            }
            out_of_coins = matches!(ready, Err(Error::NoFunds(_)));
            let trouble = last_trouble.is_some_and(|at| at.elapsed() < RETRY);
            publish(
                &mut sponsor,
                &config,
                passed.is_ok() && ready.is_ok() && !trouble,
                shared,
            );
            last_pass = Instant::now();
            next_pass = last_pass + config.poll;
        }
        match commands.recv_timeout(next_pass.saturating_duration_since(Instant::now())) {
            Ok(Command::Quote {
                request,
                proof,
                reply,
            }) => {
                // the wallet may have given up meanwhile. Or we are stopping: dropping the reply
                // tells the wallet we're unavailable, and gives it no invoice nobody will follow
                if reply.is_closed() || shared.stopping.load(Ordering::SeqCst) {
                    continue;
                }
                // a repeat after a lost reply: the wallet may have seen that quote, so it stays
                match sponsor.repeated(&request) {
                    Ok(None) => {}
                    repeated => {
                        let _ = reply.send(repeated.map(|q| q.expect("repeated")));
                        continue;
                    }
                }
                // as it is now, not as last published
                let difficulty = pow_difficulty(&mut sponsor, &config);
                shared.published.write().expect("lock").pow_difficulty = difficulty;
                let client_ref = request.client_ref.as_deref().unwrap_or_default();
                if !proof.meets(client_ref, difficulty, now()) {
                    let _ = reply.send(Err(Error::InvalidPow { difficulty }));
                    continue;
                }
                match quote(&mut sponsor, &request) {
                    // we began stopping meanwhile: nobody has seen the invoice, so it can go
                    Ok(quote) if shared.stopping.load(Ordering::SeqCst) => {
                        if let Err(e) = sponsor.withdraw(&quote) {
                            log::warn!("withdrawing quote {}: {e}", quote.quote_id);
                        }
                    }
                    Ok(quote) => {
                        last_trouble = None;
                        let id = quote.quote_id.clone();
                        let report = sponsor.report(&id).expect("just quoted");
                        let mut published = shared.published.write().expect("lock");
                        published.reports.insert(id.clone(), report);
                        published.client_refs.extend(quote.client_ref.clone());
                        drop(published);
                        // too late: nobody has seen the invoice, so it can go at once
                        if let Err(Ok(quote)) = reply.send(Ok(quote)) {
                            log::warn!("quote {id} took too long");
                            if let Err(e) = sponsor.withdraw(&quote) {
                                log::warn!("withdrawing quote {id}: {e}");
                            }
                            let mut published = shared.published.write().expect("lock");
                            published.reports.remove(&id);
                        }
                    }
                    Err(e) => {
                        log::info!("no quote: {e}");
                        if matches!(e, Error::Rgb(_) | Error::Rpc(_) | Error::Store(_)) {
                            last_trouble = Some(Instant::now());
                            shared.published.write().expect("lock").accepting_quotes = false;
                        }
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Ok(Command::Cancel { quote_id, reply }) => {
                let cancelled = sponsor.cancel(&quote_id);
                if cancelled.is_ok()
                    && let Some(report) = sponsor.report(&quote_id)
                {
                    let mut published = shared.published.write().expect("lock");
                    published.reports.insert(quote_id, report);
                }
                let _ = reply.send(cancelled);
            }
            Ok(Command::Notify) => next_pass = next_pass.min(last_pass + MIN_PAUSE),
            Ok(Command::Stop) => return sponsor,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return sponsor,
        }
    }
}

fn quote(sponsor: &mut Sponsor, request: &QuoteRequest) -> Result<Quote, Error> {
    sponsor.check_request(&request.asset_id, request.vsize)?;
    // or each request would read the node's whole UTXO set while the pool is empty
    sponsor.check_ready(request.vsize, request.topup.as_ref())?;
    sponsor.quote_request(request)
}

/// See [`pow::difficulty`]: by whichever runs lower, the UTXO slots or the pool's coins. The
/// highest if we can't count the slots.
fn pow_difficulty(sponsor: &mut Sponsor, config: &Config) -> u32 {
    let max = config.max_pow_difficulty;
    let (free, total) = sponsor.free_coins();
    let coins = pow::difficulty(free, total, max);
    match sponsor.free_slots() {
        Ok((free, total)) => pow::difficulty(free, total, max).max(coins),
        Err(e) => {
            log::warn!("counting UTXO slots: {e}");
            max
        }
    }
}

fn publish(sponsor: &mut Sponsor, config: &Config, accepting_quotes: bool, shared: &Shared) {
    let pow_difficulty = pow_difficulty(sponsor, config);
    let pricing = sponsor.pricing();
    let assets = sponsor.assets().iter().map(|asset_id| Asset {
        asset_id: asset_id.clone(),
        min_fee_amount: pricing.asset_fee(MIN_PARENT_VSIZE, None),
        max_fee_amount: pricing.asset_fee(pricing.max_vsize(), None),
    });
    let published = Published {
        accepting_quotes,
        pow_difficulty,
        terms: Terms::new(sponsor, config),
        assets: assets.collect(),
        reports: sponsor.reports(),
        client_refs: sponsor.client_refs(),
    };
    *shared.published.write().expect("lock") = published;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn terms() -> Terms {
        Terms {
            network: Network::Regtest,
            pricing: Pricing {
                fee_rate: 2,
                max_fee_rate: 50,
                units_per_sat: (1, 1),
                max_parent_vsize: 1_000,
                max_topup_sats: 10_000,
            },
            quote_ttl_secs: 3_600,
            keep_secs: 604_800,
            max_pow_difficulty: 24,
        }
    }

    /// What the fake asks for: quick to compute, but not met by chance.
    pub(crate) const FAKE_POW_DIFFICULTY: u32 = 8;

    /// A service whose sponsor only answers quote requests, with `answer`.
    pub(crate) fn fake(
        reports: HashMap<String, Report>,
        answer: impl Fn(&QuoteRequest) -> Result<Quote, Error> + Send + 'static,
    ) -> Service {
        let (service, commands) = Service::new(Published {
            accepting_quotes: true,
            pow_difficulty: FAKE_POW_DIFFICULTY,
            terms: terms(),
            assets: vec![Asset {
                asset_id: "rgb:usdt".to_string(),
                min_fee_amount: 450,
                max_fee_amount: 2_320,
            }],
            reports: reports.clone(),
            client_refs: HashSet::new(),
        });
        thread::spawn(move || {
            for command in commands {
                match command {
                    Command::Quote {
                        request,
                        proof,
                        reply,
                    } => {
                        let client_ref = request.client_ref.as_deref().unwrap_or_default();
                        let answered = match proof.meets(client_ref, FAKE_POW_DIFFICULTY, now()) {
                            true => answer(&request),
                            false => Err(Error::InvalidPow {
                                difficulty: FAKE_POW_DIFFICULTY,
                            }),
                        };
                        let _ = reply.send(answered);
                    }
                    // a quote that the fake knows has a payment
                    Command::Cancel { quote_id, reply } => {
                        let known = reports.contains_key(&quote_id);
                        let _ = reply.send(Err(match known {
                            true => Error::QuoteInUse(quote_id),
                            false => Error::UnknownQuote(quote_id),
                        }));
                    }
                    Command::Notify => {}
                    Command::Stop => break,
                }
            }
        });
        service
    }

    fn report(state: &'static str) -> Report {
        Report {
            state,
            released: false,
            txid: None,
            child_txid: None,
            fee_rate: None,
            confirmations: None,
            reason: None,
            topup_txid: None,
        }
    }

    fn request() -> QuoteRequest {
        QuoteRequest {
            asset_id: "rgb:usdt".to_string(),
            vsize: 300,
            topup: None,
            client_ref: None,
        }
    }

    #[test]
    fn notifications_are_merged() {
        let (service, commands) = Service::new(Published::new(terms()));
        let reports = [("open", "quoted"), ("done", "settled")];
        service.shared.published.write().unwrap().reports =
            reports.map(|(id, s)| (id.to_string(), report(s))).into();
        assert!(!service.notify("unknown"));
        assert!(service.notify("done"));
        assert!(commands.try_recv().is_err());
        for _ in 0..100 {
            assert!(service.notify("open"));
        }
        assert!(matches!(commands.try_recv(), Ok(Command::Notify)));
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn bad_proof_takes_no_place_in_the_queue() {
        let (service, _commands) = Service::new(Published::new(terms()));
        for _ in 0..MAX_WAITING {
            service.commands.try_send(Command::Notify).unwrap();
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client_ref = "a".repeat(32);
        let request = QuoteRequest {
            client_ref: Some(client_ref.clone()),
            ..request()
        };
        let refused = rt.block_on(service.quote(request.clone(), Proof::solve("", 0, 0)));
        assert!(matches!(
            refused,
            Err(QuoteError::Refused(Error::InvalidPow { difficulty: 24 }))
        ));
        // a repeat needs none, so it gets as far as the queue
        let published = &service.shared.published;
        published.write().unwrap().client_refs.insert(client_ref);
        let busy = rt.block_on(service.quote(request, Proof::solve("", 0, 0)));
        assert!(matches!(busy, Err(QuoteError::Busy)));
    }

    #[test]
    fn quote_requests_beyond_the_queue_are_refused() {
        let (service, commands) = Service::new(Published::new(terms()));
        service.shared.published.write().unwrap().pow_difficulty = 0;
        for _ in 0..MAX_WAITING {
            service.commands.try_send(Command::Notify).unwrap();
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        let busy = rt.block_on(service.quote(request(), Proof::solve("", 0, 0)));
        assert!(matches!(busy, Err(QuoteError::Busy)));
        drop(commands);
        let stopped = rt.block_on(service.quote(request(), Proof::solve("", 0, 0)));
        assert!(matches!(stopped, Err(QuoteError::Unavailable)));
    }
}
