//! Hyperliquid public market data. One task owns one WebSocket and shares it
//! between every subscriber: N clients on BTC cost one upstream subscription.
use crate::model::*;
use anyhow::{Context, Result, bail, ensure};
use base64::prelude::*;
use flate2::read::DeflateDecoder;
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};

pub const NAME: &str = "hyperliquid";
const URL: &str = "wss://api.hyperliquid.xyz/ws";
/// Books arrive about twice a second, so this long without one is a fault.
const STALE_AFTER: Duration = Duration::from_secs(5);
/// The venue drops connections it hasn't heard from in 60 seconds.
const PING_EVERY: Duration = Duration::from_secs(30);
/// Nothing at all from the venue for this long, pongs included: reconnect.
const DEAD_AFTER: Duration = Duration::from_secs(45);
/// Stay connected this long after the last subscriber leaves, so repeated
/// one-shot quotes don't run into the venue's connection limit.
const IDLE_LINGER: Duration = Duration::from_secs(60);
/// The venue serves this many candles per series and no more.
const MAX_CANDLES: usize = 5000;
const TRADES_KEPT: usize = 300;
const META_ID: u64 = 0;

type Series = (String, Interval);

enum Command {
    Subscribe(String, oneshot::Sender<watch::Receiver<MarketSnapshot>>),
    Release(String),
    SubscribeCandles(Series, oneshot::Sender<watch::Receiver<Candles>>),
    ReleaseCandles(Series),
    History(Series, u64),
    SubscribeTrades(String, oneshot::Sender<watch::Receiver<Tape>>),
    ReleaseTrades(String),
    Status(oneshot::Sender<ProviderStatus>),
    Markets(oneshot::Sender<Vec<String>>),
}

#[derive(Clone)]
pub struct Hyperliquid {
    commands: mpsc::UnboundedSender<Command>,
    /// Book diffs don't fully say which grouping they are for, so each grouping
    /// in use has a connection of its own. There are five besides the finest,
    /// and the venue allows ten connections.
    grouped: Arc<Mutex<HashMap<u16, mpsc::UnboundedSender<Command>>>>,
}

/// Recent trades, oldest first.
#[derive(Clone, Debug, Default)]
pub struct Tape {
    pub trades: VecDeque<Trade>,
    /// How many trades there have ever been, so a reader can tell which are new.
    pub total: u64,
}

/// A live feed. Dropping it releases the upstream subscription.
pub struct Subscription<T> {
    pub updates: watch::Receiver<T>,
    release: Option<Command>,
    commands: mpsc::UnboundedSender<Command>,
}

impl<T> Drop for Subscription<T> {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = self.commands.send(release);
        }
    }
}

impl Hyperliquid {
    /// The task only ends if it fails, so the daemon should watch the handle.
    pub fn spawn() -> (Self, JoinHandle<()>) {
        let (commands, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(Actor::default().run(rx));
        (Self { commands, grouped: Arc::default() }, task)
    }

    pub async fn subscribe(&self, market: &str) -> Result<Subscription<MarketSnapshot>> {
        let (tx, rx) = oneshot::channel();
        self.commands.send(Command::Subscribe(market.into(), tx))?;
        Ok(Subscription {
            updates: rx.await?,
            release: Some(Command::Release(market.into())),
            commands: self.commands.clone(),
        })
    }

    /// The book with prices rounded to `grouping` times the finest step.
    pub async fn grouped_book(&self, market: &str, grouping: u16) -> Result<Subscription<MarketSnapshot>> {
        let commands = {
            let mut grouped = self.grouped.lock().unwrap();
            let running = grouped.get(&grouping).filter(|c| !c.is_closed()).cloned();
            running.unwrap_or_else(|| {
                let (commands, rx) = mpsc::unbounded_channel();
                tokio::spawn(Actor { grouping, ..Default::default() }.run(rx));
                grouped.insert(grouping, commands.clone());
                commands
            })
        };
        Self { commands, grouped: self.grouped.clone() }.subscribe(market).await
    }

    pub async fn trades(&self, market: &str) -> Result<Subscription<Tape>> {
        let (tx, rx) = oneshot::channel();
        self.commands.send(Command::SubscribeTrades(market.into(), tx))?;
        Ok(Subscription {
            updates: rx.await?,
            release: Some(Command::ReleaseTrades(market.into())),
            commands: self.commands.clone(),
        })
    }

    /// Loads older candles for a series someone is subscribed to.
    pub fn load_history(&self, market: String, interval: Interval, from_ms: u64) -> Result<()> {
        Ok(self.commands.send(Command::History((market, interval), from_ms))?)
    }

    pub async fn candles(&self, market: &str, interval: Interval) -> Result<Subscription<Candles>> {
        let (tx, rx) = oneshot::channel();
        let series = (market.to_string(), interval);
        self.commands.send(Command::SubscribeCandles(series.clone(), tx))?;
        Ok(Subscription {
            updates: rx.await?,
            release: Some(Command::ReleaseCandles(series)),
            commands: self.commands.clone(),
        })
    }

    pub async fn status(&self) -> Result<ProviderStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands.send(Command::Status(tx))?;
        Ok(rx.await?)
    }

    pub async fn markets(&self) -> Result<Vec<String>> {
        let (tx, rx) = oneshot::channel();
        self.commands.send(Command::Markets(tx))?;
        Ok(timeout(Duration::from_secs(10), rx).await.context("the venue did not answer in time")??)
    }
}

struct Feed {
    tx: watch::Sender<MarketSnapshot>,
    subscribers: usize,
    last_book: Option<Instant>,
    /// Bids and asks, best first. `None` until this connection sends a snapshot.
    book: Option<[Vec<Level>; 2]>,
}

struct CandleFeed {
    tx: watch::Sender<Candles>,
    subscribers: usize,
    by_time: BTreeMap<u64, Candle>,
    history_id: u64,
    /// A request for older candles that hasn't been answered yet.
    older_id: Option<u64>,
    no_older: bool,
}

struct TradeFeed {
    tx: watch::Sender<Tape>,
    subscribers: usize,
}

#[derive(Default)]
struct Actor {
    feeds: BTreeMap<String, Feed>,
    candle_feeds: BTreeMap<Series, CandleFeed>,
    trade_feeds: BTreeMap<String, TradeFeed>,
    /// Above 1, this connection carries only books at that grouping.
    grouping: u16,
    listed: Option<HashSet<String>>,
    waiting_markets: Vec<oneshot::Sender<Vec<String>>>,
    connected: bool,
    connections_opened: u64,
    next_id: u64,
    outbox: Vec<Value>,
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Command>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            while !self.is_needed() {
                let Some(command) = rx.recv().await else { return };
                self.command(command);
            }
            let started = Instant::now();
            let result = self.session(&mut rx).await;
            self.connected = false;
            self.outbox.clear();
            for feed in self.feeds.values_mut() {
                feed.set_status(FeedStatus::Disconnected);
            }
            let Err(error) = result else { continue };
            eprintln!("hyperliquid: {error:#}; retrying in {backoff:?}");
            if started.elapsed() > Duration::from_secs(60) {
                backoff = Duration::from_secs(1);
            }
            // Keep answering clients while waiting to retry.
            let retry = sleep(backoff);
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    _ = &mut retry => break,
                    command = rx.recv() => match command {
                        Some(command) => self.command(command),
                        None => return,
                    },
                }
            }
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }

    /// Runs one connection. `Ok` means it closed because nobody needed it.
    async fn session(&mut self, rx: &mut mpsc::UnboundedReceiver<Command>) -> Result<()> {
        let (socket, _) = timeout(Duration::from_secs(10), connect_async(URL))
            .await
            .context("connecting timed out")?
            .context("connecting")?;
        let (mut sink, mut stream) = socket.split();
        self.connected = true;
        self.connections_opened += 1;
        self.outbox.clear();
        self.outbox.push(info_request(META_ID, json!({ "type": "meta" })));
        for market in self.feeds.keys().cloned().collect::<Vec<_>>() {
            self.open_feed(&market);
        }
        for series in self.candle_feeds.keys().cloned().collect::<Vec<_>>() {
            self.open_candles(&series);
        }
        for market in self.trade_feeds.keys().cloned().collect::<Vec<_>>() {
            self.outbox.push(json!({ "method": "subscribe", "subscription": trade_subscription(&market) }));
        }

        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let (mut last_heard, mut last_ping) = (Instant::now(), Instant::now());
        let mut idle_since: Option<Instant> = None;
        loop {
            for message in std::mem::take(&mut self.outbox) {
                sink.send(Message::text(message.to_string())).await?;
            }
            tokio::select! {
                message = stream.next() => {
                    last_heard = Instant::now();
                    match message.context("the venue closed the connection")?? {
                        Message::Text(text) => {
                            if let Err(error) = self.message(&text) {
                                eprintln!("hyperliquid: ignored a message: {error:#}");
                            }
                        }
                        Message::Close(frame) => bail!("the venue closed the connection: {frame:?}"),
                        _ => {}
                    }
                }
                command = rx.recv() => match command {
                    Some(command) => self.command(command),
                    None => return Ok(()),
                },
                _ = tick.tick() => {
                    for feed in self.feeds.values_mut() {
                        if feed.last_book.is_some_and(|at| at.elapsed() > STALE_AFTER) {
                            feed.set_status(FeedStatus::Stale);
                        }
                    }
                    if last_heard.elapsed() > DEAD_AFTER {
                        bail!("nothing from the venue for {DEAD_AFTER:?}");
                    }
                    if last_ping.elapsed() > PING_EVERY {
                        last_ping = Instant::now();
                        self.outbox.push(json!({ "method": "ping" }));
                    }
                    if self.is_needed() {
                        idle_since = None;
                    } else if idle_since.get_or_insert_with(Instant::now).elapsed() > IDLE_LINGER {
                        return Ok(());
                    }
                }
            }
        }
    }

    fn is_needed(&self) -> bool {
        !self.feeds.is_empty() || !self.candle_feeds.is_empty() || !self.trade_feeds.is_empty() || !self.waiting_markets.is_empty()
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Subscribe(market, reply) => {
                let is_new = !self.feeds.contains_key(&market);
                let feed = self.feeds.entry(market.clone()).or_insert_with(|| Feed {
                    tx: watch::channel(MarketSnapshot::empty(NAME, &market)).0,
                    subscribers: 0,
                    last_book: None,
                    book: None,
                });
                feed.subscribers += 1;
                // If the client has already gone, its Release never comes.
                if reply.send(feed.tx.subscribe()).is_err() {
                    feed.subscribers -= 1;
                }
                if feed.subscribers == 0 {
                    self.feeds.remove(&market);
                } else if is_new && self.connected {
                    self.open_feed(&market);
                }
            }
            Command::Release(market) => {
                let Some(feed) = self.feeds.get_mut(&market) else { return };
                feed.subscribers -= 1;
                if feed.subscribers == 0 {
                    let opened = feed.tx.borrow().status != FeedStatus::UnknownMarket;
                    self.feeds.remove(&market);
                    if self.connected && opened {
                        for subscription in self.subscriptions(&market) {
                            self.outbox.push(json!({ "method": "unsubscribe", "subscription": subscription }));
                        }
                    }
                }
            }
            Command::SubscribeCandles(series, reply) => {
                let is_new = !self.candle_feeds.contains_key(&series);
                let feed = self.candle_feeds.entry(series.clone()).or_insert_with(|| CandleFeed {
                    tx: watch::channel(Candles { market: series.0.clone(), interval: series.1, candles: vec![] }).0,
                    subscribers: 0,
                    by_time: BTreeMap::new(),
                    history_id: 0,
                    older_id: None,
                    no_older: false,
                });
                if reply.send(feed.tx.subscribe()).is_ok() {
                    feed.subscribers += 1;
                    if is_new && self.connected {
                        self.open_candles(&series);
                    }
                } else if is_new {
                    self.candle_feeds.remove(&series);
                }
            }
            Command::ReleaseCandles(series) => {
                let Some(feed) = self.candle_feeds.get_mut(&series) else { return };
                feed.subscribers -= 1;
                if feed.subscribers == 0 {
                    self.candle_feeds.remove(&series);
                    if self.connected && self.may_be_listed(&series.0) {
                        self.outbox.push(json!({ "method": "unsubscribe", "subscription": candle_subscription(&series) }));
                    }
                }
            }
            Command::History(series, from_ms) => {
                let Some(feed) = self.candle_feeds.get_mut(&series) else { return };
                let Some((&oldest, _)) = feed.by_time.first_key_value() else { return };
                if !self.connected || feed.no_older || feed.older_id.is_some() || from_ms >= oldest {
                    return;
                }
                self.next_id += 1;
                feed.older_id = Some(self.next_id);
                self.outbox.push(candle_request(self.next_id, &series, from_ms, oldest - 1));
            }
            Command::SubscribeTrades(market, reply) => {
                let is_new = !self.trade_feeds.contains_key(&market);
                let feed = self
                    .trade_feeds
                    .entry(market.clone())
                    .or_insert_with(|| TradeFeed { tx: watch::channel(Tape::default()).0, subscribers: 0 });
                if reply.send(feed.tx.subscribe()).is_ok() {
                    feed.subscribers += 1;
                    if is_new && self.connected && self.may_be_listed(&market) {
                        self.outbox.push(json!({ "method": "subscribe", "subscription": trade_subscription(&market) }));
                    }
                } else if is_new {
                    self.trade_feeds.remove(&market);
                }
            }
            Command::ReleaseTrades(market) => {
                let Some(feed) = self.trade_feeds.get_mut(&market) else { return };
                feed.subscribers -= 1;
                if feed.subscribers == 0 {
                    self.trade_feeds.remove(&market);
                    if self.connected && self.may_be_listed(&market) {
                        self.outbox.push(json!({ "method": "unsubscribe", "subscription": trade_subscription(&market) }));
                    }
                }
            }
            Command::Status(reply) => {
                let _ = reply.send(ProviderStatus {
                    provider: NAME.into(),
                    capabilities: vec!["market_data.realtime".into(), "market_data.candles".into(), "market_data.trades".into(), "market_data.markets".into()],
                    connected: self.connected,
                    connections_opened: self.connections_opened,
                    feeds: self
                        .feeds
                        .iter()
                        .map(|(market, feed)| FeedInfo {
                            market: market.clone(),
                            subscribers: feed.subscribers,
                            status: feed.tx.borrow().status,
                        })
                        .collect(),
                    candles: self.candle_feeds.keys().map(|(m, i)| format!("{m} {}", i.name())).collect(),
                });
            }
            Command::Markets(reply) => match &self.listed {
                Some(listed) => {
                    let _ = reply.send(sorted(listed));
                }
                None => self.waiting_markets.push(reply),
            },
        }
    }

    fn open_feed(&mut self, market: &str) {
        let Some(feed) = self.feeds.get_mut(market) else { return };
        if self.listed.as_ref().is_some_and(|listed| !listed.contains(market)) {
            feed.set_status(FeedStatus::UnknownMarket);
            return;
        }
        feed.book = None;
        for subscription in self.subscriptions(market) {
            self.outbox.push(json!({ "method": "subscribe", "subscription": subscription }));
        }
    }

    fn may_be_listed(&self, market: &str) -> bool {
        self.listed.as_ref().is_none_or(|listed| listed.contains(market))
    }

    fn open_candles(&mut self, series: &Series) {
        if !self.may_be_listed(&series.0) {
            return;
        }
        let Some(feed) = self.candle_feeds.get_mut(series) else { return };
        self.next_id += 1;
        feed.history_id = self.next_id;
        feed.older_id = None;
        let now = now_ms();
        // A full day of one-minute candles, which VWAP needs.
        let count = if series.1 == Interval::M1 { 1500 } else { 500 };
        self.outbox.push(json!({ "method": "subscribe", "subscription": candle_subscription(series) }));
        self.outbox.push(candle_request(self.next_id, series, now - count * series.1.millis(), now));
    }

    fn subscriptions(&self, market: &str) -> Vec<Value> {
        let mut subscriptions = vec![self.book_subscription(market)];
        if self.grouping <= 1 {
            subscriptions.push(json!({ "type": "activeAssetCtx", "coin": market }));
        }
        subscriptions
    }

    /// `l2` rather than the simpler `l2Book`, which can go 18 seconds between
    /// updates while `l2` keeps sending two a second.
    fn book_subscription(&self, market: &str) -> Value {
        let mut subscription = json!({ "type": "l2", "c": market });
        // Significant figures, and what the last one is rounded to a multiple of.
        let (figures, multiple) = match self.grouping {
            2 => (Some(5), Some(2)),
            5 => (Some(5), Some(5)),
            10 => (Some(4), None),
            100 => (Some(3), None),
            1000 => (Some(2), None),
            _ => (None, None),
        };
        if let Some(figures) = figures {
            subscription["s"] = figures.into();
        }
        if let Some(multiple) = multiple {
            subscription["m"] = multiple.into();
        }
        subscription
    }

    fn message(&mut self, text: &str) -> Result<()> {
        let message: Value = serde_json::from_str(text)?;
        let data = &message["data"];
        match message["channel"].as_str().unwrap_or_default() {
            "l2" => return self.book(data),
            "activeAssetCtx" => {
                let Some(feed) = self.feeds.get_mut(data["coin"].as_str().unwrap_or_default()) else {
                    return Ok(());
                };
                let ctx = &data["ctx"];
                let stats = MarketStats {
                    mark: decimal(&ctx["markPx"]),
                    oracle: decimal(&ctx["oraclePx"]),
                    prev_day: decimal(&ctx["prevDayPx"]),
                    day_volume_usd: decimal(&ctx["dayNtlVlm"]),
                    open_interest: decimal(&ctx["openInterest"]),
                    funding: decimal(&ctx["funding"]),
                    // Perpetuals here pay funding every hour, on the hour.
                    next_funding_ms: Some((now_ms() / 3_600_000 + 1) * 3_600_000),
                };
                feed.tx.send_if_modified(|s| {
                    let changed = s.stats != stats;
                    s.stats = stats;
                    changed
                });
            }
            "candle" => {
                // The docs say Candle[]; accept a bare candle as well.
                let candles = data.as_array().map_or(std::slice::from_ref(data), Vec::as_slice);
                for candle in candles {
                    let (market, interval) = (candle["s"].as_str(), candle["i"].as_str());
                    let feed = self
                        .candle_feeds
                        .iter_mut()
                        .find(|((m, i), _)| Some(m.as_str()) == market && Some(i.name()) == interval);
                    if let Some((_, feed)) = feed {
                        feed.add(std::slice::from_ref(candle), false);
                    }
                }
            }
            "trades" => {
                for trade in data.as_array().context("trades are not a list")? {
                    let Some(feed) = self.trade_feeds.get_mut(trade["coin"].as_str().unwrap_or_default()) else {
                        continue;
                    };
                    let trade = Trade {
                        id: trade["tid"].as_u64().context("a trade has no ID")?,
                        t: trade["time"].as_u64().context("a trade has no time")?,
                        price: decimal(&trade["px"]).context("a trade has no price")?,
                        size: decimal(&trade["sz"]).context("a trade has no size")?,
                        buy: trade["side"] == "B",
                    };
                    feed.tx.send_if_modified(|tape| {
                        // Resubscribing replays recent trades.
                        let is_new = !tape.trades.iter().any(|known| known.id == trade.id);
                        if is_new {
                            tape.trades.push_back(trade);
                            tape.total += 1;
                            if tape.trades.len() > TRADES_KEPT {
                                tape.trades.pop_front();
                            }
                        }
                        is_new
                    });
                }
            }
            "post" => {
                let id = data["id"].as_u64().context("a reply has no id")?;
                let payload = &data["response"]["payload"];
                if data["response"]["type"] == "error" {
                    bail!("request {id} failed: {payload}");
                }
                if id == META_ID {
                    self.meta(&payload["data"])?;
                } else if let Some(feed) = self.candle_feeds.values_mut().find(|f| f.history_id == id) {
                    feed.add(payload["data"].as_array().context("history is not a list")?, true);
                } else if let Some(feed) = self.candle_feeds.values_mut().find(|f| f.older_id == Some(id)) {
                    feed.older_id = None;
                    let candles = payload["data"].as_array().context("history is not a list")?;
                    feed.no_older = candles.is_empty();
                    feed.add(candles, true);
                }
            }
            "error" => bail!("the venue reported: {data}"),
            _ => {}
        }
        Ok(())
    }

    /// A snapshot under `s`, or a diff under `u` (plain) or `c` (compressed).
    fn book(&mut self, data: &Value) -> Result<()> {
        if let Some(snapshot) = data.get("s") {
            let market = snapshot["coin"].as_str().unwrap_or_default();
            let Some(feed) = self.feeds.get_mut(market) else { return Ok(()) };
            let side = |i: usize| levels(&snapshot["levels"][i], "px", "sz");
            feed.book = Some([side(0)?, side(1)?]);
            feed.publish_book(snapshot["time"].as_u64());
            return Ok(());
        }
        let diff = match data["c"].as_str() {
            Some(packed) => unpack(packed)?,
            None => data["u"].clone(),
        };
        let market = diff["c"].as_str().context("a diff names no market")?;
        let resubscribe = self.book_subscription(market);
        let Some(feed) = self.feeds.get_mut(market) else { return Ok(()) };
        // Diffs mean nothing until the snapshot they build on has arrived.
        let Some(book) = &mut feed.book else { return Ok(()) };
        if let Err(error) = apply_diff(book, &diff) {
            // Never show a book that might be wrong: start over from a snapshot.
            feed.book = None;
            feed.set_status(FeedStatus::Stale);
            for method in ["unsubscribe", "subscribe"] {
                self.outbox.push(json!({ "method": method, "subscription": resubscribe.clone() }));
            }
            return Err(error.context(format!("resyncing the {market} book")));
        }
        feed.publish_book(diff["t"].as_u64());
        Ok(())
    }

    fn meta(&mut self, data: &Value) -> Result<()> {
        let listed: HashSet<String> = data["universe"]
            .as_array()
            .context("the market list has no universe")?
            .iter()
            .filter(|m| m["isDelisted"] != true)
            .filter_map(|m| m["name"].as_str().map(Into::into))
            .collect();
        for (market, feed) in &mut self.feeds {
            if !listed.contains(market) {
                feed.set_status(FeedStatus::UnknownMarket);
            }
        }
        for reply in self.waiting_markets.drain(..) {
            let _ = reply.send(sorted(&listed));
        }
        self.listed = Some(listed);
        Ok(())
    }
}

impl Feed {
    fn publish_book(&mut self, venue_time_ms: Option<u64>) {
        let Some([bids, asks]) = &self.book else { return };
        self.last_book = Some(Instant::now());
        self.tx.send_modify(|s| {
            s.mid = match (bids.first(), asks.first()) {
                (Some(bid), Some(ask)) => Some(((bid.price + ask.price) / Decimal::TWO).normalize()),
                _ => None,
            };
            (s.bids, s.asks) = (bids.clone(), asks.clone());
            s.status = FeedStatus::Live;
            s.venue_time_ms = venue_time_ms;
            s.received_ms = Some(now_ms());
        });
    }

    fn set_status(&mut self, status: FeedStatus) {
        self.tx.send_if_modified(|s| {
            // Once a market is known not to exist, a reconnect doesn't change that.
            let changed = s.status != status && s.status != FeedStatus::UnknownMarket;
            if changed {
                s.status = status;
            }
            changed
        });
    }
}

impl CandleFeed {
    /// Live candles that beat the history reply must survive it, since the
    /// reply can hold an older copy of the candle still forming.
    fn add(&mut self, candles: &[Value], history: bool) {
        for value in candles {
            let field = |name: &str| decimal(&value[name]);
            let (Some(t), Some(o), Some(h), Some(l), Some(c), Some(v)) =
                (value["t"].as_u64(), field("o"), field("h"), field("l"), field("c"), field("v"))
            else {
                continue;
            };
            let candle = Candle { t, o, h, l, c, v };
            match self.by_time.get(&t) {
                Some(known) if history && known.v >= candle.v => {}
                _ => drop(self.by_time.insert(t, candle)),
            }
        }
        while self.by_time.len() > MAX_CANDLES {
            self.by_time.pop_first();
        }
        // Until history arrives there is one lone candle; hold that back.
        if history || !self.tx.borrow().candles.is_empty() {
            self.tx.send_modify(|s| s.candles = self.by_time.values().cloned().collect());
        }
    }
}

fn trade_subscription(market: &str) -> Value {
    json!({ "type": "trades", "coin": market })
}

fn candle_request(id: u64, series: &Series, from_ms: u64, to_ms: u64) -> Value {
    info_request(
        id,
        json!({ "type": "candleSnapshot", "req": {
            "coin": series.0, "interval": series.1.name(), "startTime": from_ms, "endTime": to_ms,
        }}),
    )
}

fn candle_subscription((market, interval): &Series) -> Value {
    json!({ "type": "candle", "coin": market, "interval": interval.name() })
}

/// Base64 around a raw DEFLATE stream of JSON.
fn unpack(packed: &str) -> Result<Value> {
    let bytes = BASE64_STANDARD.decode(packed)?;
    Ok(serde_json::from_reader(DeflateDecoder::new(&bytes[..]))?)
}

/// Removes the levels at `r` (indexes into the previous book), then adds or
/// replaces the levels in `l` by price. Fails if the result can't be a book.
fn apply_diff(book: &mut [Vec<Level>; 2], diff: &Value) -> Result<()> {
    for (i, side) in book.iter_mut().enumerate() {
        let mut removed = diff["r"][i]
            .as_array()
            .context("a diff has no removals")?
            .iter()
            .map(|index| index.as_u64().map(|n| n as usize).context("an index is not a number"))
            .collect::<Result<Vec<_>>>()?;
        removed.sort_unstable();
        removed.dedup();
        for index in removed.into_iter().rev() {
            ensure!(index < side.len(), "a diff removes level {index} of {}", side.len());
            side.remove(index);
        }
        for level in levels(&diff["l"][i], "p", "s")? {
            // Bids run from high to low, asks from low to high.
            let position = side.binary_search_by(|l| {
                let order = l.price.cmp(&level.price);
                if i == 0 { order.reverse() } else { order }
            });
            match position {
                Ok(at) => side[at] = level,
                Err(at) => side.insert(at, level),
            }
        }
    }
    if let (Some(bid), Some(ask)) = (book[0].first(), book[1].first()) {
        ensure!(bid.price < ask.price, "the book is crossed: {} / {}", bid.price, ask.price);
    }
    Ok(())
}

fn info_request(id: u64, payload: Value) -> Value {
    json!({ "method": "post", "id": id, "request": { "type": "info", "payload": payload } })
}

fn sorted(markets: &HashSet<String>) -> Vec<String> {
    let mut markets: Vec<_> = markets.iter().cloned().collect();
    markets.sort();
    markets
}

fn decimal(value: &Value) -> Option<Decimal> {
    Decimal::from_str(value.as_str()?).ok()
}

fn levels(value: &Value, price: &str, size: &str) -> Result<Vec<Level>> {
    value
        .as_array()
        .context("a book side is not a list")?
        .iter()
        .map(|level| {
            Ok(Level {
                price: decimal(&level[price]).context("a level has no price")?,
                size: decimal(&level[size]).context("a level has no size")?,
            })
        })
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subscribe(actor: &mut Actor, market: &str) -> watch::Receiver<MarketSnapshot> {
        let (tx, mut rx) = oneshot::channel();
        actor.command(Command::Subscribe(market.into(), tx));
        rx.try_recv().unwrap()
    }

    fn sent(actor: &mut Actor, method: &str) -> usize {
        std::mem::take(&mut actor.outbox).iter().filter(|m| m["method"] == method).count()
    }

    #[test]
    fn clients_share_one_upstream_feed() {
        let mut actor = Actor { connected: true, ..Default::default() };
        let _a = subscribe(&mut actor, "BTC");
        assert_eq!(sent(&mut actor, "subscribe"), 2);
        let _b = subscribe(&mut actor, "BTC");
        assert_eq!(sent(&mut actor, "subscribe"), 0);
        actor.command(Command::Release("BTC".into()));
        assert_eq!(sent(&mut actor, "unsubscribe"), 0);
        actor.command(Command::Release("BTC".into()));
        assert_eq!(sent(&mut actor, "unsubscribe"), 2);
        assert!(actor.feeds.is_empty());
    }

    const SNAPSHOT: &str = r#"{"channel":"l2","data":{"s":{"coin":"BTC","time":7,"levels":[
        [{"px":"99.0","sz":"1.5","n":1},{"px":"98","sz":"1","n":1}],[{"px":"100.0","sz":"2","n":1}]]}}}"#;

    fn prices(levels: &[Level]) -> Vec<String> {
        levels.iter().map(|l| format!("{}x{}", l.price, l.size)).collect()
    }

    #[test]
    fn diffs_update_the_snapshot() {
        let mut actor = Actor { connected: true, ..Default::default() };
        let rx = subscribe(&mut actor, "BTC");
        // Before the snapshot, a diff has nothing to apply to.
        let diff = r#"{"channel":"l2","data":{"u":{"c":"BTC","t":8,"l":[[{"p":"98.5","s":"3"},{"p":"98","s":"4"}],[{"p":"101","s":"1"}]],"r":[[0],[]]}}}"#;
        actor.message(diff).unwrap();
        assert_eq!(rx.borrow().status, FeedStatus::Connecting);

        actor.message(SNAPSHOT).unwrap();
        assert_eq!(rx.borrow().status, FeedStatus::Live);
        assert_eq!(rx.borrow().mid, Decimal::from_str("99.5").ok());
        actor.message(diff).unwrap();
        let s = rx.borrow();
        assert_eq!(prices(&s.bids), ["98.5x3", "98x4"]);
        assert_eq!(prices(&s.asks), ["100.0x2", "101x1"]);
        assert_eq!(s.venue_time_ms, Some(8));
    }

    #[test]
    fn an_impossible_book_is_dropped_and_resynced() {
        for diff in [
            r#"{"c":"BTC","t":8,"l":[[{"p":"100.5","s":"3"}],[]],"r":[[],[]]}"#, // crossed
            r#"{"c":"BTC","t":8,"l":[[],[]],"r":[[5],[]]}"#,                     // no such level
        ] {
            let mut actor = Actor { connected: true, ..Default::default() };
            let rx = subscribe(&mut actor, "BTC");
            actor.message(SNAPSHOT).unwrap();
            actor.outbox.clear();
            assert!(actor.message(&format!(r#"{{"channel":"l2","data":{{"u":{diff}}}}}"#)).is_err());
            assert_eq!(rx.borrow().status, FeedStatus::Stale);
            assert_eq!(prices(&rx.borrow().bids), ["99.0x1.5", "98x1"]);
            assert_eq!(sent(&mut actor, "subscribe"), 1);
            actor.message(SNAPSHOT).unwrap();
            assert_eq!(rx.borrow().status, FeedStatus::Live);
        }
    }

    #[test]
    fn unpacks_the_example_from_the_venue_docs() {
        let packed = "q1ZyCnFWsqpWyk0syg6oULJSsjQ3NTDQM1Wq1VFyDfFAkTI2MzXQMwJLVVRWWfmFuTiiyBuamOoZKdXWAgA=";
        assert_eq!(unpack(packed).unwrap()["BTC"]["markPx"], "97500.5");
    }

    #[test]
    fn unlisted_market_is_reported_and_stays_that_way() {
        let mut actor = Actor { connected: true, ..Default::default() };
        let rx = subscribe(&mut actor, "NOPE");
        actor.meta(&json!({ "universe": [{ "name": "BTC" }] })).unwrap();
        assert_eq!(rx.borrow().status, FeedStatus::UnknownMarket);
        actor.feeds.get_mut("NOPE").unwrap().set_status(FeedStatus::Disconnected);
        assert_eq!(rx.borrow().status, FeedStatus::UnknownMarket);
    }
}
