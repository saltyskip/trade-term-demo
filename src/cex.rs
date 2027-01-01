//! Spot market data from centralized exchanges. Every feed (a book, a tape or a
//! candle series) is one task with one WebSocket, shared by all its subscribers
//! and closed a while after the last one leaves. What differs between exchanges
//! is in `binance` and `coinbase`.
use crate::model::*;
use crate::venues::{Subscription, Tape};
use crate::{binance, coinbase};
use anyhow::{Context, Result, bail, ensure};
use futures_util::future::BoxFuture;
use futures_util::{FutureExt, SinkExt, StreamExt};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

const LEVELS_SHOWN: usize = 50;
const TRADES_KEPT: usize = 300;
const MAX_CANDLES: usize = 5000;
const PUBLISH_EVERY: Duration = Duration::from_millis(200);
/// Pings are answered even in a quiet market, so silence means a fault.
const PING_EVERY: Duration = Duration::from_secs(3);
const STALE_AFTER: Duration = Duration::from_secs(10);
const DEAD_AFTER: Duration = Duration::from_secs(30);
const IDLE_LINGER: Duration = Duration::from_secs(30);
const PRODUCTS_FOR: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Exchange {
    Binance,
    Coinbase,
}

impl Exchange {
    pub fn name(self) -> &'static str {
        match self {
            Self::Binance => "binance",
            Self::Coinbase => "coinbase",
        }
    }
}

/// A listed market and the steps its orders must follow.
#[derive(Clone, Debug, PartialEq)]
pub struct Product {
    /// `BTC-USD`, whatever the exchange itself calls it.
    pub symbol: String,
    pub base: String,
    pub quote: String,
    pub price_step: Decimal,
    pub size_step: Decimal,
    pub min_size: Decimal,
    /// The least an order can be worth, in the quote currency.
    pub min_value: Decimal,
    pub tradable: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Topic {
    Book,
    Trades,
    Candles(Interval),
}

/// What an exchange's messages boil down to.
#[derive(Debug, PartialEq)]
pub enum Event {
    /// Replaces the book. Bids then asks, in any order.
    Snapshot([Vec<Level>; 2]),
    /// Sets sizes by price; zero removes. `ids` are the first and last update
    /// it covers, where the exchange numbers them.
    Diff { ids: Option<(u64, u64)>, levels: [Vec<Level>; 2] },
    /// Oldest first. `replay` marks trades from before we subscribed.
    Trades { replay: bool, trades: Vec<Trade> },
    Candle(Candle),
    Stats { prev_day: Option<Decimal>, day_volume_usd: Option<Decimal> },
}

struct Entry<T> {
    tx: Arc<watch::Sender<T>>,
    /// How far back someone wants candles to go.
    from: Arc<watch::Sender<u64>>,
}

type Feeds<K, T> = Mutex<HashMap<K, Entry<T>>>;

struct Inner {
    exchange: Exchange,
    http: reqwest::Client,
    books: Feeds<(String, u16), MarketSnapshot>,
    tapes: Feeds<String, Tape>,
    series: Feeds<(String, Interval), Candles>,
    products: tokio::sync::Mutex<Option<(Instant, Arc<Vec<Product>>)>>,
    open_sockets: AtomicUsize,
    sockets_opened: AtomicU64,
}

#[derive(Clone)]
pub struct Cex(Arc<Inner>);

/// Joins the feed for `key`, or starts it with `start`.
fn join<K: Eq + Hash + Clone, T>(
    feeds: &Feeds<K, T>,
    key: K,
    empty: impl FnOnce() -> T,
    start: impl FnOnce(K, Arc<watch::Sender<T>>, watch::Receiver<u64>),
) -> Subscription<T> {
    let mut feeds = feeds.lock().unwrap();
    let updates = match feeds.get(&key) {
        Some(entry) => entry.tx.subscribe(),
        None => {
            let (tx, updates) = watch::channel(empty());
            let (from, wanted) = watch::channel(u64::MAX);
            let tx = Arc::new(tx);
            feeds.insert(key.clone(), Entry { tx: tx.clone(), from: Arc::new(from) });
            start(key, tx, wanted);
            updates
        }
    };
    Subscription { updates, _release: None }
}

/// Forgets a feed nobody is reading. Under the same lock as `join`, so nobody
/// can join a feed that is on its way out.
fn retire<K: Eq + Hash, T>(feeds: &Feeds<K, T>, key: &K) -> bool {
    let mut feeds = feeds.lock().unwrap();
    let unused = feeds.get(key).is_none_or(|entry| entry.tx.receiver_count() == 0);
    if unused {
        feeds.remove(key);
    }
    unused
}

/// How a session ended without failing.
enum End {
    Unused,
    NotListed,
}

impl Cex {
    pub fn new(exchange: Exchange) -> Result<Self> {
        Ok(Self(Arc::new(Inner {
            exchange,
            http: http_client()?,
            books: Feeds::default(),
            tapes: Feeds::default(),
            series: Feeds::default(),
            products: Default::default(),
            open_sockets: AtomicUsize::new(0),
            sockets_opened: AtomicU64::new(0),
        })))
    }

    fn market(&self, symbol: &str) -> String {
        format!("{}:{symbol}", self.0.exchange.name())
    }

    /// The book with prices rounded to `grouping` times the fifth significant
    /// figure, or unrounded at 1. Each grouping is a feed of its own.
    pub fn book(&self, symbol: &str, grouping: u16) -> Subscription<MarketSnapshot> {
        let empty = || MarketSnapshot::empty(self.0.exchange.name(), &self.market(symbol));
        join(&self.0.books, (symbol.to_string(), grouping), empty, |key, tx, _| {
            let cex = self.clone();
            tokio::spawn(async move {
                let status = |status| {
                    tx.send_if_modified(|s: &mut MarketSnapshot| std::mem::replace(&mut s.status, status) != status);
                };
                let session = || cex.book_session(&key, &tx).boxed();
                cex.keep_running(session, status, || retire(&cex.0.books, &key)).await;
            });
        })
    }

    pub fn trades(&self, symbol: &str) -> Subscription<Tape> {
        join(&self.0.tapes, symbol.to_string(), Tape::default, |key, tx, _| {
            let cex = self.clone();
            tokio::spawn(async move {
                let session = || cex.trade_session(&key, &tx).boxed();
                cex.keep_running(session, |_| {}, || retire(&cex.0.tapes, &key)).await;
            });
        })
    }

    pub fn candles(&self, symbol: &str, interval: Interval) -> Subscription<Candles> {
        let empty = || Candles { market: self.market(symbol), interval, candles: vec![] };
        join(&self.0.series, (symbol.to_string(), interval), empty, |key, tx, wanted| {
            let cex = self.clone();
            tokio::spawn(async move {
                let session = || cex.candle_session(&key, &tx, wanted.clone()).boxed();
                cex.keep_running(session, |_| {}, || retire(&cex.0.series, &key)).await;
            });
        })
    }

    pub fn load_history(&self, symbol: &str, interval: Interval, from_ms: u64) {
        if let Some(entry) = self.0.series.lock().unwrap().get(&(symbol.to_string(), interval)) {
            entry.from.send_replace(from_ms);
        }
    }

    pub fn status(&self) -> ProviderStatus {
        let books = self.0.books.lock().unwrap();
        let mut feeds: Vec<_> = books
            .iter()
            .filter(|((_, grouping), _)| *grouping == 1)
            .map(|((symbol, _), entry)| FeedInfo {
                market: self.market(symbol),
                subscribers: entry.tx.receiver_count(),
                status: entry.tx.borrow().status,
            })
            .collect();
        feeds.sort_by(|a, b| a.market.cmp(&b.market));
        let mut candles: Vec<_> =
            self.0.series.lock().unwrap().keys().map(|(symbol, i)| format!("{symbol} {}", i.name())).collect();
        candles.sort();
        ProviderStatus {
            provider: self.0.exchange.name().into(),
            capabilities: ["market_data.realtime", "market_data.candles", "market_data.trades", "market_data.markets", "orders"]
                .map(Into::into)
                .into(),
            connected: self.0.open_sockets.load(Ordering::Relaxed) > 0,
            connections_opened: self.0.sockets_opened.load(Ordering::Relaxed),
            feeds,
            candles,
        }
    }

    pub async fn products(&self) -> Result<Arc<Vec<Product>>> {
        // Held while downloading, so many feeds starting at once ask only once.
        let mut products = self.0.products.lock().await;
        if let Some((at, list)) = &*products
            && at.elapsed() < PRODUCTS_FOR
        {
            return Ok(list.clone());
        }
        let list = Arc::new(match self.0.exchange {
            Exchange::Binance => binance::products(&self.0.http).await?,
            Exchange::Coinbase => coinbase::products(&self.0.http).await?,
        });
        *products = Some((Instant::now(), list.clone()));
        Ok(list)
    }

    pub async fn product(&self, symbol: &str) -> Result<Option<Product>> {
        Ok(self.products().await?.iter().find(|p| p.symbol == symbol).cloned())
    }

    pub async fn markets(&self) -> Result<Vec<String>> {
        let products = self.products().await?;
        let mut markets: Vec<_> = products.iter().filter(|p| p.tradable).map(|p| self.market(&p.symbol)).collect();
        markets.sort();
        Ok(markets)
    }

    /// Runs sessions until nobody needs the feed, waiting longer after each failure.
    async fn keep_running<'a>(
        &self,
        session: impl Fn() -> BoxFuture<'a, Result<End>>,
        status: impl Fn(FeedStatus),
        retire: impl Fn() -> bool,
    ) {
        let mut backoff = Duration::from_secs(1);
        loop {
            let started = Instant::now();
            match session().await {
                Ok(End::Unused) => {}
                Ok(End::NotListed) => {
                    status(FeedStatus::UnknownMarket);
                    while !retire() {
                        sleep(Duration::from_secs(1)).await;
                    }
                    return;
                }
                Err(error) => {
                    status(FeedStatus::Disconnected);
                    eprintln!("{}: {error:#}; retrying in {backoff:?}", self.0.exchange.name());
                    if started.elapsed() > Duration::from_secs(60) {
                        backoff = Duration::from_secs(1);
                    }
                    sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            }
            if retire() {
                return;
            }
        }
    }

    async fn connect(&self, symbol: &str, topic: Topic) -> Result<Socket> {
        let (url, requests) = match self.0.exchange {
            Exchange::Binance => (binance::STREAM, binance::subscribe(symbol, topic)),
            Exchange::Coinbase => (coinbase::STREAM, coinbase::subscribe(symbol, topic)),
        };
        let (mut stream, _) =
            timeout(Duration::from_secs(10), connect_async(url)).await.context("connecting timed out")?.context("connecting")?;
        for request in requests {
            stream.send(Message::text(request.to_string())).await?;
        }
        self.0.open_sockets.fetch_add(1, Ordering::Relaxed);
        self.0.sockets_opened.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        Ok(Socket { stream, owner: self.clone(), sequence: None, last_heard: now, last_ping: now, unused_since: None })
    }

    async fn book_session(&self, (symbol, grouping): &(String, u16), tx: &watch::Sender<MarketSnapshot>) -> Result<End> {
        let Some(product) = self.product(symbol).await? else { return Ok(End::NotListed) };
        let mut socket = self.connect(symbol, Topic::Book).await?;
        let mut book = Book::default();
        let mut stats = MarketStats::default();
        let mut dirty = false;
        let mut tick = ticker(PUBLISH_EVERY);
        loop {
            tokio::select! {
                events = socket.next() => for event in events? {
                    match event {
                        Event::Snapshot(levels) => { book = Book::new(levels, None); dirty = true }
                        Event::Diff { ids, levels } => {
                            if ids.is_some() && !book.ready {
                                // The stream is buffering behind this, so nothing is missed.
                                let (levels, last) = binance::book(&self.0.http, symbol).await?;
                                book = Book::new(levels, Some(last));
                            }
                            dirty |= book.apply(ids, levels)?;
                        }
                        Event::Stats { prev_day, day_volume_usd } => {
                            (stats.prev_day, stats.day_volume_usd) = (prev_day, day_volume_usd);
                            dirty = true;
                        }
                        _ => {}
                    }
                },
                _ = tick.tick() => {
                    if !socket.upkeep(tx.receiver_count() > 0).await? {
                        return Ok(End::Unused);
                    }
                    if socket.last_heard.elapsed() > STALE_AFTER {
                        tx.send_if_modified(|s| std::mem::replace(&mut s.status, FeedStatus::Stale) != FeedStatus::Stale);
                    } else if book.ready && (dirty || tx.borrow().status == FeedStatus::Stale) {
                        let [bids, asks] = book.top(*grouping, &product)?;
                        dirty = false;
                        tx.send_modify(|s| {
                            s.mid = match (bids.first(), asks.first()) {
                                (Some(bid), Some(ask)) => Some(((bid.price + ask.price) / Decimal::TWO).normalize()),
                                _ => None,
                            };
                            (s.bids, s.asks, s.stats) = (bids, asks, stats.clone());
                            s.status = FeedStatus::Live;
                            s.received_ms = Some(now_ms());
                        });
                    }
                }
            }
        }
    }

    async fn trade_session(&self, symbol: &String, tx: &watch::Sender<Tape>) -> Result<End> {
        if self.product(symbol).await?.is_none() {
            return Ok(End::NotListed);
        }
        let mut socket = self.connect(symbol, Topic::Trades).await?;
        if self.0.exchange == Exchange::Binance {
            let recent = binance::recent_trades(&self.0.http, symbol).await?;
            tx.send_modify(|tape| recent.into_iter().for_each(|trade| _ = tape.add(trade, TRADES_KEPT)));
        }
        let mut tick = ticker(Duration::from_secs(1));
        loop {
            tokio::select! {
                events = socket.next() => for event in events? {
                    if let Event::Trades { trades, .. } = event {
                        tx.send_if_modified(|tape| {
                            trades.into_iter().fold(false, |any, trade| tape.add(trade, TRADES_KEPT) || any)
                        });
                    }
                },
                _ = tick.tick() => if !socket.upkeep(tx.receiver_count() > 0).await? { return Ok(End::Unused) },
            }
        }
    }

    async fn fetch_candles(&self, symbol: &str, interval: Interval, from: u64, to: u64) -> Result<Vec<Candle>> {
        let page = match self.0.exchange {
            Exchange::Binance => 1000,
            Exchange::Coinbase => 300,
        } * interval.millis();
        let (mut start, mut candles) = (from, vec![]);
        while start <= to {
            let end = to.min(start + page - 1);
            candles.extend(match self.0.exchange {
                Exchange::Binance => binance::candles(&self.0.http, symbol, interval, start, end).await?,
                Exchange::Coinbase => coinbase::candles(&self.0.http, symbol, interval, start, end).await?,
            });
            start = end + 1;
        }
        Ok(candles)
    }

    async fn candle_session(
        &self,
        (symbol, interval): &(String, Interval),
        tx: &watch::Sender<Candles>,
        mut wanted: watch::Receiver<u64>,
    ) -> Result<End> {
        if self.product(symbol).await?.is_none() {
            return Ok(End::NotListed);
        }
        let mut socket = self.connect(symbol, Topic::Candles(*interval)).await?;
        let mut list: BTreeMap<u64, Candle> = tx.borrow().candles.iter().map(|c| (c.t, c.clone())).collect();
        // A full day of one-minute candles, which VWAP needs.
        let count = if *interval == Interval::M1 { 1500 } else { 500 };
        // Reaches back to the last candle we have, so a long outage leaves no gap.
        let from = (now_ms() - count * interval.millis()).min(list.keys().next_back().copied().unwrap_or(u64::MAX));
        merge(&mut list, self.fetch_candles(symbol, *interval, from, now_ms()).await?);
        let (mut dirty, mut no_older) = (true, false);
        let mut refreshed = Instant::now();
        let mut tick = ticker(PUBLISH_EVERY);
        loop {
            tokio::select! {
                events = socket.next() => for event in events? {
                    match event {
                        Event::Candle(candle) => { list.insert(candle.t, candle); dirty = true }
                        Event::Trades { replay: false, trades } => {
                            trades.iter().for_each(|trade| fold(&mut list, *interval, trade));
                            dirty = true;
                        }
                        _ => {}
                    }
                },
                _ = wanted.changed() => {
                    let from = *wanted.borrow_and_update();
                    let Some(&oldest) = list.keys().next() else { continue };
                    if from < oldest && !no_older && list.len() < MAX_CANDLES {
                        let from = from.max(oldest.saturating_sub((MAX_CANDLES - list.len()) as u64 * interval.millis()));
                        let older = self.fetch_candles(symbol, *interval, from, oldest - 1).await?;
                        no_older = older.is_empty();
                        merge(&mut list, older);
                        dirty = true;
                    }
                }
                _ = tick.tick() => {
                    if !socket.upkeep(tx.receiver_count() > 0).await? {
                        return Ok(End::Unused);
                    }
                    // Candles built from trades drift a little; the exchange's own put them right.
                    if self.0.exchange == Exchange::Coinbase && refreshed.elapsed() > Duration::from_secs(30) {
                        refreshed = Instant::now();
                        let recent = self.fetch_candles(symbol, *interval, now_ms() - 2 * interval.millis(), now_ms()).await?;
                        merge(&mut list, recent);
                        dirty = true;
                    }
                    if std::mem::take(&mut dirty) {
                        while list.len() > MAX_CANDLES {
                            list.pop_first();
                        }
                        tx.send_modify(|s| s.candles = list.values().cloned().collect());
                    }
                }
            }
        }
    }
}

/// A reply can hold an older copy of the candle still forming, so for that one
/// the copy with more volume wins.
fn merge(list: &mut BTreeMap<u64, Candle>, candles: Vec<Candle>) {
    let newest = candles.iter().map(|c| c.t).max();
    for candle in candles {
        let forming = Some(candle.t) == newest;
        match list.get(&candle.t) {
            Some(known) if forming && known.v >= candle.v => {}
            _ => drop(list.insert(candle.t, candle)),
        }
    }
}

/// Adds a trade to the candle it falls in.
fn fold(list: &mut BTreeMap<u64, Candle>, interval: Interval, trade: &Trade) {
    let (t, price) = (trade.t - trade.t % interval.millis(), trade.price);
    if list.keys().next_back().is_some_and(|&newest| t < newest) {
        return;
    }
    let candle = list.entry(t).or_insert(Candle { t, o: price, h: price, l: price, c: price, v: Decimal::ZERO });
    (candle.h, candle.l, candle.c) = (candle.h.max(price), candle.l.min(price), price);
    candle.v += trade.size;
}

#[derive(Default)]
struct Book {
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
    /// Whether a snapshot has arrived for diffs to build on.
    ready: bool,
    last: Option<u64>,
    /// Whether a diff has followed the snapshot yet.
    joined: bool,
}

impl Book {
    fn new(levels: [Vec<Level>; 2], last: Option<u64>) -> Self {
        let [bids, asks] = levels.map(|side| side.into_iter().filter(|l| !l.size.is_zero()).map(|l| (l.price, l.size)).collect());
        Self { bids, asks, ready: true, last, joined: false }
    }

    /// Fails if an update is missing: a book with a hole in it is wrong.
    fn apply(&mut self, ids: Option<(u64, u64)>, levels: [Vec<Level>; 2]) -> Result<bool> {
        if !self.ready {
            return Ok(false);
        }
        if let (Some((first, last)), Some(seen)) = (ids, self.last) {
            if last <= seen {
                return Ok(false);
            }
            ensure!(if self.joined { first == seen + 1 } else { first <= seen + 1 }, "book updates {} to {first} are missing", seen + 1);
            (self.last, self.joined) = (Some(last), true);
        }
        for (side, levels) in [&mut self.bids, &mut self.asks].into_iter().zip(levels) {
            for level in levels {
                if level.size.is_zero() { side.remove(&level.price) } else { side.insert(level.price, level.size) };
            }
        }
        Ok(true)
    }

    /// The best levels of each side, best first.
    fn top(&self, grouping: u16, product: &Product) -> Result<[Vec<Level>; 2]> {
        let best = self.bids.keys().next_back().zip(self.asks.keys().next());
        if let Some((bid, ask)) = best {
            ensure!(bid < ask, "the {} book is crossed: {bid} / {ask}", product.symbol);
        }
        let step = best.filter(|_| grouping > 1).map(|(bid, _)| figure_step(*bid) * Decimal::from(grouping));
        let side = |levels: &mut dyn Iterator<Item = (&Decimal, &Decimal)>, up: bool| {
            let mut list: Vec<Level> = vec![];
            for (price, size) in levels {
                let price = step.map_or(*price, |step| {
                    let steps = price / step;
                    step * if up { steps.ceil() } else { steps.floor() }
                });
                if let Some(last) = list.last_mut().filter(|last| last.price == price) {
                    last.size += size;
                } else if list.len() < LEVELS_SHOWN {
                    list.push(Level { price, size: *size });
                } else {
                    break;
                }
            }
            for level in &mut list {
                level.price = shown(level.price, product.price_step);
                level.size = level.size.normalize();
            }
            list
        };
        Ok([side(&mut self.bids.iter().rev(), false), side(&mut self.asks.iter(), true)])
    }
}

/// The value of a price's fifth significant figure.
pub fn figure_step(price: Decimal) -> Decimal {
    let (mut step, mut top) = (Decimal::new(1, 4), Decimal::TEN);
    while price >= top {
        (step, top) = (step * Decimal::TEN, top * Decimal::TEN);
    }
    while price < top / Decimal::TEN && step.scale() < 20 {
        (step, top) = (step / Decimal::TEN, top / Decimal::TEN);
    }
    step.normalize()
}

/// Every price with as many decimals as the market has, so columns line up.
fn shown(price: Decimal, step: Decimal) -> Decimal {
    let mut price = price.normalize();
    let places = step.normalize().scale();
    if price.scale() < places {
        price.rescale(places);
    }
    price
}

pub fn round_to(value: Decimal, step: Decimal, up: bool) -> Decimal {
    if step.is_zero() {
        return value;
    }
    let strategy = if up { RoundingStrategy::ToPositiveInfinity } else { RoundingStrategy::ToZero };
    ((value / step).round_dp_with_strategy(0, strategy) * step).normalize()
}

struct Socket {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    owner: Cex,
    sequence: Option<u64>,
    last_heard: Instant,
    last_ping: Instant,
    unused_since: Option<Instant>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.owner.0.open_sockets.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Socket {
    async fn next(&mut self) -> Result<Vec<Event>> {
        let message = self.stream.next().await.context("the venue closed the connection")??;
        self.last_heard = Instant::now();
        let text = match message {
            Message::Text(text) => text,
            Message::Close(frame) => bail!("the venue closed the connection: {frame:?}"),
            _ => return Ok(vec![]),
        };
        let message: Value = serde_json::from_str(&text)?;
        match self.owner.0.exchange {
            Exchange::Binance => binance::events(&message),
            Exchange::Coinbase => {
                // Every message on a connection is numbered, so a gap means one was lost.
                if let Some(n) = message["sequence_num"].as_u64() {
                    ensure!(self.sequence.is_none_or(|last| n == last + 1), "message {n} came after {:?}", self.sequence);
                    self.sequence = Some(n);
                }
                coinbase::events(&message)
            }
        }
    }

    /// Call often. False once the feed has gone unused for a while.
    async fn upkeep(&mut self, used: bool) -> Result<bool> {
        ensure!(self.last_heard.elapsed() < DEAD_AFTER, "nothing from the venue for {DEAD_AFTER:?}");
        if self.last_ping.elapsed() > PING_EVERY {
            self.last_ping = Instant::now();
            self.stream.send(Message::Ping(Default::default())).await?;
        }
        if used {
            self.unused_since = None;
            return Ok(true);
        }
        Ok(self.unused_since.get_or_insert_with(Instant::now).elapsed() < IDLE_LINGER)
    }
}

fn ticker(period: Duration) -> tokio::time::Interval {
    let mut tick = interval(period);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick
}

pub fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent("opentrade")
        // The Hyperliquid SDK brings in another TLS library, which would take over.
        .use_rustls_tls()
        .timeout(Duration::from_secs(15))
        // Requests can carry signatures, which must not follow a redirect elsewhere.
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// Why a request to a venue didn't work, and whether it might have anyway.
#[derive(Debug)]
pub enum Failure {
    Rejected(String),
    /// The venue may have acted on it.
    Unknown(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Rejected(why) | Self::Unknown(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Failure {}

/// Sends a request and reads the JSON reply. Never puts the URL in an error,
/// since a signed one is a secret.
pub async fn send(request: reqwest::RequestBuilder) -> Result<Value, Failure> {
    let response = request.send().await.map_err(|error| {
        let never_sent = error.is_connect() || error.is_builder();
        let why = format!("{:#}", anyhow::Error::from(error.without_url()));
        if never_sent { Failure::Rejected(why) } else { Failure::Unknown(why) }
    })?;
    let status = response.status();
    let text = response.text().await.map_err(|error| Failure::Unknown(error.without_url().to_string()))?;
    let body: Option<Value> = serde_json::from_str(&text).ok();
    if status.is_success() {
        return body.ok_or_else(|| Failure::Unknown("the reply is not JSON".into()));
    }
    let said = body.as_ref().and_then(|b| ["msg", "message", "error"].iter().find_map(|name| b[*name].as_str()));
    let why = format!("{} ({})", said.unwrap_or("the venue refused the request"), status.as_u16());
    Err(if status.is_server_error() { Failure::Unknown(why) } else { Failure::Rejected(why) })
}

pub fn decimal(value: &Value) -> Option<Decimal> {
    let text = value.as_str()?;
    Decimal::from_str(text).or_else(|_| Decimal::from_scientific(text)).ok().map(|d| d.normalize())
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn side(levels: &[(&str, &str)]) -> Vec<Level> {
        levels.iter().map(|(p, s)| Level { price: d(p), size: d(s) }).collect()
    }

    fn product() -> Product {
        Product {
            symbol: "BTC-USD".into(),
            base: "BTC".into(),
            quote: "USD".into(),
            price_step: d("0.01"),
            size_step: d("0.00001"),
            min_size: d("0.00001"),
            min_value: d("1"),
            tradable: true,
        }
    }

    #[test]
    fn a_missing_book_update_is_an_error() {
        let mut book = Book::new([side(&[("99", "1")]), side(&[("101", "1")])], Some(10));
        let none = || [vec![], vec![]];
        assert!(!book.apply(Some((5, 10)), none()).unwrap(), "older than the snapshot");
        assert!(book.apply(Some((9, 12)), [side(&[("99", "0"), ("98", "2")]), vec![]]).unwrap());
        assert_eq!(book.top(1, &product()).unwrap()[0], side(&[("98.00", "2")]));
        assert!(book.apply(Some((13, 13)), none()).unwrap());
        assert!(book.apply(Some((15, 15)), none()).is_err());
        let mut late = Book::new(none(), Some(10));
        assert!(late.apply(Some((12, 13)), none()).is_err());
    }

    #[test]
    fn grouping_rounds_away_from_the_middle() {
        let book = Book::new(
            [side(&[("49861.46", "1"), ("49860.10", "2"), ("49858", "4")]), side(&[("49861.47", "1"), ("49862.5", "2")])],
            None,
        );
        let [bids, asks] = book.top(2, &product()).unwrap();
        assert_eq!(bids, side(&[("49860.00", "3"), ("49858.00", "4")]));
        assert_eq!(asks, side(&[("49862.00", "1"), ("49864.00", "2")]));
        assert_eq!((figure_step(d("49861")), figure_step(d("0.0123"))), (d("1"), d("0.000001")));
        assert!(Book::new([side(&[("2", "1")]), side(&[("1", "1")])], None).top(1, &product()).is_err());
    }

    #[test]
    fn trades_build_the_forming_candle() {
        let mut list = BTreeMap::new();
        let trade = |t, price: &str| Trade { id: t, t, price: d(price), size: d("1"), buy: true };
        for trade in [trade(60_000, "10"), trade(61_000, "12"), trade(62_000, "9"), trade(120_000, "11"), trade(63_000, "99")] {
            fold(&mut list, Interval::M1, &trade);
        }
        let first = &list[&60_000];
        assert_eq!((first.o, first.h, first.l, first.c, first.v), (d("10"), d("12"), d("9"), d("9"), d("3")));
        assert_eq!(list[&120_000].v, d("1"));
        // A reply from before the last trades must not undo them.
        let older = Candle { v: d("0.5"), ..list[&120_000].clone() };
        merge(&mut list, vec![older]);
        assert_eq!(list[&120_000].v, d("1"));
    }

    #[test]
    fn rounding_follows_the_step() {
        assert_eq!(round_to(d("0.0020059"), d("0.00001"), false), d("0.002"));
        assert_eq!(round_to(d("100.001"), d("0.01"), true), d("100.01"));
    }
}
