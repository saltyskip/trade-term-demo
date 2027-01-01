//! Accounts and orders. Every order from every client, human or agent, goes
//! through `place`, which is where an account's limits are enforced. No request
//! ever returns a key. A key is kept by `vault`, and its account's limits with
//! it, so that editing a file can't raise them.
use crate::cex::{Exchange, Failure, Product, http_client, now_ms, round_to};
use crate::model::{FeedStatus, Level, MarketSnapshot};
use crate::protocol::home;
use crate::venues::Venues;
use crate::{binance, coinbase, hyperliquid_orders as hyperliquid, platform, vault};
use anyhow::{Context, Result, bail, ensure};
use futures_util::future::join_all;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::timeout;

/// Limits are in dollars, so only markets priced in these can be traded.
const DOLLARS: &[&str] = &["USD", "USDT", "USDC", "FDUSD"];
/// How far from the middle a market order may fill.
const MAX_SLIP: Decimal = Decimal::from_parts(1, 0, 0, false, 2);
const PAPER_CASH: Decimal = Decimal::from_parts(10_000, 0, 0, false, 0);
/// How many times its cash a paper account may have in perpetuals.
const PAPER_LEVERAGE: Decimal = Decimal::from_parts(5, 0, 0, false, 0);
const DAY_MS: u64 = 86_400_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Venue {
    Hyperliquid,
    Binance,
    Coinbase,
}

impl Venue {
    pub fn name(self) -> &'static str {
        match self {
            Self::Hyperliquid => "hyperliquid",
            Self::Binance => "binance",
            Self::Coinbase => "coinbase",
        }
    }

    /// The name everything else knows a market by.
    fn market(self, symbol: &str) -> String {
        if self == Self::Hyperliquid { symbol.into() } else { format!("{}:{symbol}", self.name()) }
    }
}

/// Text that must not end up in a log.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(text: String) -> Self {
        Self(text)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("[secret]")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Pretend money, filled here against the live book. Needs no key.
    Paper,
    /// The exchange's own test system.
    Test,
    /// Real money.
    Live,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    pub venue: Venue,
    pub mode: Mode,
    /// The most one order can be worth, in dollars.
    pub max_order: Decimal,
    /// The most that can be ordered in one UTC day, buys and sells together.
    pub max_day: Decimal,
    /// Whether the real account is in the vault, and this is only a copy.
    #[serde(default)]
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<Secret>,
}

/// An account as clients see it: without its key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountInfo {
    pub name: String,
    pub venue: Venue,
    pub mode: Mode,
    pub max_order: Decimal,
    pub max_day: Decimal,
    pub used_today: Decimal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Balance {
    pub asset: String,
    pub free: Decimal,
    /// Set aside for open orders.
    pub held: Decimal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn name(self) -> &'static str {
        match self {
            Self::Buy => "buy",
            Self::Sell => "sell",
        }
    }
}

/// What is held in a perpetual. Below zero is short.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub market: String,
    pub size: Decimal,
    pub entry: Decimal,
    #[serde(default)]
    pub pnl: Option<Decimal>,
    #[serde(default)]
    pub liquidation: Option<Decimal>,
}

/// An account and everything in it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Holdings {
    pub account: AccountInfo,
    pub balances: Vec<Balance>,
    pub orders: Vec<Order>,
    pub positions: Vec<Position>,
}

/// What someone asks for. Exactly one of `usd` and `size` is set.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrderRequest {
    pub account: String,
    /// `BTC-USD`, or just `BTC` for the exchange's main dollar market.
    pub market: String,
    pub side: Side,
    #[serde(default)]
    pub usd: Option<Decimal>,
    /// In units of the base asset.
    #[serde(default)]
    pub size: Option<Decimal>,
    /// Rest at this price. Without it, fill now or not at all.
    #[serde(default)]
    pub limit: Option<Decimal>,
    /// Only ever shrink a position. Such orders are free of the limits, which
    /// must never keep anyone in a losing trade.
    #[serde(default)]
    pub reduce_only: bool,
}

/// What an order would do.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ticket {
    pub account: String,
    pub mode: Mode,
    pub market: String,
    pub side: Side,
    pub size: Decimal,
    /// The expected price: the average over the book, or the limit.
    pub price: Decimal,
    /// The worst price it can fill at.
    pub worst: Decimal,
    /// Expected value in dollars, before fees.
    pub value: Decimal,
    pub rests: bool,
    #[serde(default)]
    pub reduce_only: bool,
}

impl Ticket {
    /// What it takes from the limits.
    fn counted(&self) -> Decimal {
        if self.reduce_only { Decimal::ZERO } else { self.value }
    }
}

/// What an exchange is told.
#[derive(Clone, Debug)]
pub struct NewOrder {
    pub client_id: String,
    pub side: Side,
    pub size: Decimal,
    pub price: Decimal,
    /// Cancel whatever doesn't fill at once.
    pub now_or_never: bool,
    pub reduce_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Open,
    Filled,
    /// Finished without filling completely. `filled` says how much did.
    Cancelled,
    Rejected,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Order {
    pub id: String,
    pub market: String,
    pub side: Side,
    pub price: Decimal,
    pub size: Decimal,
    pub filled: Decimal,
    pub average: Option<Decimal>,
    pub status: OrderStatus,
    #[serde(default)]
    pub reduce_only: bool,
    /// Unix milliseconds.
    pub t: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Paper {
    /// Totals, including what open orders have set aside.
    totals: BTreeMap<String, Decimal>,
    orders: Vec<Order>,
    #[serde(default)]
    positions: BTreeMap<String, Position>,
    next_id: u64,
}

#[derive(Default)]
struct State {
    accounts: BTreeMap<String, Account>,
    /// Accounts already read from the vault, keys and all.
    unlocked: HashMap<String, Account>,
    paper: BTreeMap<String, Paper>,
    /// Dollars ordered, by account, and the UTC day that is about.
    used: HashMap<String, (u64, Decimal)>,
}

pub struct Trading {
    dir: PathBuf,
    venues: Venues,
    http: reqwest::Client,
    state: Mutex<State>,
    /// Held while adding or removing an account.
    changing: tokio::sync::Mutex<()>,
}

impl Trading {
    pub fn load(venues: Venues) -> Result<Arc<Self>> {
        Self::load_from(home(), venues)
    }

    fn load_from(dir: PathBuf, venues: Venues) -> Result<Arc<Self>> {
        let mut state = State {
            accounts: read(&dir.join("accounts.json"))?,
            paper: read(&dir.join("paper.json"))?,
            used: HashMap::new(),
            unlocked: HashMap::new(),
        };
        let today = now_ms() / DAY_MS;
        let path = dir.join("orders.jsonl");
        let log = match std::fs::read_to_string(&path) {
            Ok(log) => log,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        for line in log.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
            let (Some(t), Some(account), Some(usd)) =
                (line["t"].as_u64(), line["account"].as_str(), line["usd"].as_str().and_then(|n| n.parse::<Decimal>().ok()))
            else {
                continue;
            };
            if t / DAY_MS == today {
                state.used.entry(account.into()).or_insert((today, Decimal::ZERO)).1 += usd;
            }
        }
        let resting: Vec<_> = state
            .paper
            .iter()
            .flat_map(|(name, paper)| paper.orders.iter().filter(|o| o.status == OrderStatus::Open).map(|o| (name.clone(), o.clone())))
            .collect();
        let trading = Arc::new(Self { dir, venues, http: http_client()?, state: Mutex::new(state), changing: Default::default() });
        for (name, order) in resting {
            trading.clone().match_later(name, order);
        }
        Ok(trading)
    }

    pub fn accounts(&self) -> Vec<AccountInfo> {
        let state = self.state.lock().unwrap();
        state.accounts.values().map(|account| info(account, &state)).collect()
    }

    async fn account(&self, name: &str) -> Result<Account> {
        {
            let state = self.state.lock().unwrap();
            let account = state.accounts.get(name).with_context(|| format!("no account {name:?}; see `opentrade account list`"))?;
            if !account.locked {
                return Ok(account.clone());
            }
            if let Some(account) = state.unlocked.get(name) {
                return Ok(account.clone());
            }
        }
        let bytes = vault::load(&self.dir, name).await?;
        let account: Account = serde_json::from_slice(&bytes).ok().context("the stored key is damaged; remove the account and add it again")?;
        ensure!(account.name == name, "the stored key is for another account");
        let mut state = self.state.lock().unwrap();
        ensure!(state.accounts.contains_key(name), "account {name:?} was removed");
        state.accounts.insert(name.into(), redacted(&account));
        state.unlocked.insert(name.into(), account.clone());
        Ok(account)
    }

    pub async fn add(&self, mut account: Account) -> Result<AccountInfo> {
        let _changing = self.changing.lock().await;
        let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        ensure!(!account.name.is_empty() && account.name.chars().all(ok), "an account name is letters, digits, - and _");
        ensure!(account.max_order > Decimal::ZERO && account.max_day > Decimal::ZERO, "limits must be more than zero");
        ensure!(
            !self.state.lock().unwrap().accounts.contains_key(&account.name),
            "account {:?} already exists; remove it first",
            account.name
        );
        let sandbox = account.mode == Mode::Test && account.venue == Venue::Coinbase;
        if account.mode == Mode::Paper {
            ensure!(account.key.is_none() && account.secret.is_none(), "a paper account takes no key");
        } else {
            ensure!(sandbox || account.secret.is_some(), "a {} account needs an API key", account.venue.name());
            match (account.venue, &account.secret) {
                (Venue::Coinbase, Some(secret)) => coinbase::check_key(secret.expose())?,
                // Refuses anything but an API wallet, which can't move funds.
                (Venue::Hyperliquid, Some(secret)) => {
                    account.key = Some(hyperliquid::owner(&self.http, hyperliquid_base(account.mode), secret).await?);
                }
                _ => {}
            }
            ensure!(account.key.is_some() == account.secret.is_some(), "the API key needs both its parts");
            self.balances(&account).await.context("the exchange did not accept the key")?;
        }
        if account.mode == Mode::Live {
            let can_withdraw = match account.venue {
                Venue::Binance => self.binance(&account)?.can_withdraw().await,
                Venue::Coinbase => self.coinbase(&account).can_withdraw().await,
                Venue::Hyperliquid => Ok(false),
            };
            ensure!(
                !can_withdraw.context("checking what the key may do")?,
                "this key can move funds off the exchange; make one that can only view and trade"
            );
        }
        account.locked = account.secret.is_some();
        if account.locked {
            vault::save(&self.dir, &account.name, serde_json::to_vec(&account)?).await?;
        }
        let mut state = self.state.lock().unwrap();
        let mut accounts = state.accounts.clone();
        accounts.insert(account.name.clone(), redacted(&account));
        write(&self.dir.join("accounts.json"), &accounts)?;
        state.accounts = accounts;
        if account.locked {
            state.unlocked.insert(account.name.clone(), account.clone());
        }
        Ok(info(&account, &state))
    }

    pub async fn remove(&self, name: &str) -> Result<AccountInfo> {
        let _changing = self.changing.lock().await;
        let found = self.state.lock().unwrap().accounts.get(name).cloned();
        if found.with_context(|| format!("no account {name:?}"))?.locked {
            vault::delete(&self.dir, name).await?;
        }
        let mut state = self.state.lock().unwrap();
        state.unlocked.remove(name);
        let mut accounts = state.accounts.clone();
        let account = accounts.remove(name).with_context(|| format!("no account {name:?}"))?;
        write(&self.dir.join("accounts.json"), &accounts)?;
        state.accounts = accounts;
        let mut paper = state.paper.clone();
        if paper.remove(name).is_some() {
            write(&self.dir.join("paper.json"), &paper)?;
            state.paper = paper;
        }
        Ok(info(&account, &state))
    }

    fn binance<'a>(&'a self, account: &'a Account) -> Result<binance::Client<'a>> {
        let (Some(key), Some(secret)) = (&account.key, &account.secret) else { bail!("account {:?} has no key", account.name) };
        let base = if account.mode == Mode::Live { binance::LIVE } else { binance::TEST };
        Ok(binance::Client { http: &self.http, base, key, secret })
    }

    fn coinbase<'a>(&'a self, account: &'a Account) -> coinbase::Client<'a> {
        let base = if account.mode == Mode::Live { coinbase::LIVE } else { coinbase::TEST };
        coinbase::Client { http: &self.http, base, key: account.key.as_deref().zip(account.secret.as_ref()) }
    }

    fn hyperliquid<'a>(&'a self, account: &'a Account) -> Result<hyperliquid::Client<'a>> {
        let (Some(user), Some(secret)) = (&account.key, &account.secret) else { bail!("account {:?} has no key", account.name) };
        Ok(hyperliquid::Client { http: &self.http, base: hyperliquid_base(account.mode), user, secret })
    }

    async fn balances(&self, account: &Account) -> Result<Vec<Balance>> {
        match (account.mode, account.venue) {
            (Mode::Paper, _) => self.with_paper(account, |paper| Ok(paper.balances())),
            (_, Venue::Hyperliquid) => self.hyperliquid(account)?.balances().await,
            (_, Venue::Binance) => self.binance(account)?.balances().await,
            (_, Venue::Coinbase) => self.coinbase(account).balances().await,
        }
    }

    pub async fn look(&self, name: &str) -> Result<Holdings> {
        let account = self.account(name).await?;
        let orders = async {
            match (account.mode, account.venue) {
                (Mode::Paper, _) => self.with_paper(&account, |paper| {
                    Ok(paper.orders.iter().filter(|o| o.status == OrderStatus::Open).cloned().collect())
                }),
                (_, Venue::Hyperliquid) => self.hyperliquid(&account)?.open_orders().await,
                (_, Venue::Binance) => {
                    let products = self.venues.cex(Exchange::Binance).products().await?;
                    self.binance(&account)?.open_orders(&products).await
                }
                (_, Venue::Coinbase) => self.coinbase(&account).open_orders().await,
            }
        };
        let positions = async {
            match (account.mode, account.venue) {
                (Mode::Paper, Venue::Hyperliquid) => {
                    let held: Vec<_> = self.with_paper(&account, |paper| Ok(paper.positions.values().cloned().collect()))?;
                    Ok(join_all(held.into_iter().map(|mut position: Position| async {
                        let mid = self.snapshot(&position.market).await.ok().and_then(|s| s.mid);
                        position.pnl = mid.map(|mid| (position.size * (mid - position.entry)).round_dp(2).normalize());
                        position
                    }))
                    .await)
                }
                (_, Venue::Hyperliquid) => self.hyperliquid(&account)?.positions().await,
                _ => Ok(vec![]),
            }
        };
        let (balances, orders, positions) = tokio::try_join!(self.balances(&account), orders, positions)?;
        let account = info(&account, &self.state.lock().unwrap());
        Ok(Holdings { account, balances, orders, positions })
    }

    /// Works out what an order would do and checks it against the limits.
    pub async fn preview(&self, request: &OrderRequest) -> Result<Ticket> {
        self.check(request).await.map(|(ticket, ..)| ticket)
    }

    async fn check(&self, request: &OrderRequest) -> Result<(Ticket, Account, Product)> {
        let account = self.account(&request.account).await?;
        let mut product = self.product(&account, &request.market).await?;
        let snapshot = self.snapshot(&account.venue.market(&product.symbol)).await?;
        if account.venue == Venue::Hyperliquid {
            // The step grows with the price, so go by the highest it could be.
            let price = request.limit.or(snapshot.mid.map(|mid| mid * (Decimal::ONE + MAX_SLIP))).unwrap_or(Decimal::ONE);
            product.price_step = hyperliquid::price_step(price, product.size_step);
            if request.reduce_only {
                product.min_value = Decimal::ZERO;
            }
        } else {
            ensure!(!request.reduce_only, "reduce-only is for perpetuals, and {} here is spot", account.venue.name());
        }
        let ticket = ticket(request, &account, &product, &snapshot)?;
        let state = self.state.lock().unwrap();
        within_limits(&account, ticket.counted(), used_today(&state, &account.name))?;
        drop(state);
        Ok((ticket, account, product))
    }

    async fn product(&self, account: &Account, market: &str) -> Result<Product> {
        let venue = account.venue;
        let symbol = match market.split_once(':') {
            Some((named, _)) if !named.eq_ignore_ascii_case(venue.name()) => {
                bail!("account {:?} is on {}, not {named}", account.name, venue.name())
            }
            Some((_, symbol)) => symbol,
            None => market,
        };
        let upper = symbol.to_ascii_uppercase();
        let (exchange, symbol) = match venue {
            Venue::Hyperliquid => {
                let product = hyperliquid::product(&self.http, symbol).await?;
                let product = product.with_context(|| format!("hyperliquid does not list {symbol}"))?;
                ensure!(product.tradable, "{symbol} is no longer traded");
                return Ok(product);
            }
            Venue::Binance => (Exchange::Binance, if upper.contains('-') { upper } else { format!("{upper}-USDT") }),
            Venue::Coinbase => (Exchange::Coinbase, if upper.contains('-') { upper } else { format!("{upper}-USD") }),
        };
        let product = self.venues.cex(exchange).product(&symbol).await?;
        let product = product.with_context(|| format!("{} does not list {symbol}", venue.name()))?;
        ensure!(product.tradable, "{symbol} is not open for trading right now");
        ensure!(DOLLARS.contains(&product.quote.as_str()), "{symbol} is not priced in dollars, so limits can't be applied to it");
        Ok(product)
    }

    async fn snapshot(&self, market: &str) -> Result<MarketSnapshot> {
        let mut subscription = self.venues.subscribe(market).await?;
        let live = subscription.updates.wait_for(|s| s.status == FeedStatus::Live);
        let snapshot = timeout(Duration::from_secs(10), live).await.with_context(|| format!("no live price for {market}"))??;
        Ok(snapshot.clone())
    }

    pub async fn place(self: &Arc<Self>, request: &OrderRequest) -> Result<Order> {
        let (ticket, account, product) = self.check(request).await?;
        let client_id = client_id()?;
        // Counted and on disk before it is sent, so neither a crash nor two
        // orders at once can get past the daily limit.
        self.count(&account, &ticket, &client_id)?;
        let new = NewOrder {
            client_id: client_id.clone(),
            side: ticket.side,
            size: ticket.size,
            price: ticket.worst,
            now_or_never: !ticket.rests,
            reduce_only: ticket.reduce_only,
        };
        let result = match (account.mode, account.venue) {
            (Mode::Paper, _) => self.place_on_paper(&account, &new, &product, &ticket.market).await,
            (_, Venue::Hyperliquid) => match self.hyperliquid(&account) {
                Ok(client) => client.place(&new, &product).await,
                Err(error) => Err(Failure::Rejected(format!("{error:#}"))),
            },
            (_, Venue::Binance) => match self.binance(&account) {
                Ok(client) => client.place(&new, &product).await,
                Err(error) => Err(Failure::Rejected(format!("{error:#}"))),
            },
            (_, Venue::Coinbase) => self.coinbase(&account).place(&new, &product).await,
        };
        match result {
            Ok(order) => {
                self.log(json!({ "t": now_ms(), "account": account.name, "client_id": client_id, "event": "accepted", "order": order }));
                Ok(order)
            }
            Err(Failure::Rejected(why)) => {
                self.uncount(&account, &ticket, &client_id, &why);
                bail!("rejected: {why}")
            }
            Err(Failure::Unknown(why)) => {
                self.log(json!({ "t": now_ms(), "account": account.name, "client_id": client_id, "event": "unknown", "why": why }));
                bail!("no clear answer ({why}). The order may have gone through: check the account before trying again")
            }
        }
    }

    pub async fn cancel(&self, name: &str, id: &str) -> Result<()> {
        let account = self.account(name).await?;
        match (account.mode, account.venue) {
            (Mode::Paper, _) => self.with_paper(&account, |paper| {
                let order = paper.orders.iter_mut().find(|o| o.id == id && o.status == OrderStatus::Open);
                order.with_context(|| format!("no open order {id:?}"))?.status = OrderStatus::Cancelled;
                Ok(())
            })?,
            (_, Venue::Hyperliquid) => self.hyperliquid(&account)?.cancel(id).await?,
            (_, Venue::Binance) => self.binance(&account)?.cancel(id).await?,
            (_, Venue::Coinbase) => self.coinbase(&account).cancel(id).await?,
        }
        self.log(json!({ "t": now_ms(), "account": name, "event": "cancelled", "id": id }));
        Ok(())
    }

    fn count(&self, account: &Account, ticket: &Ticket, client_id: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(state.accounts.contains_key(&account.name), "account {:?} was removed", account.name);
        let used = used_today(&state, &account.name);
        within_limits(account, ticket.counted(), used)?;
        let t = now_ms();
        self.append(json!({
            "t": t, "account": account.name, "client_id": client_id, "event": "sending", "usd": ticket.counted(), "ticket": ticket,
        }))
        .context("writing the order log")?;
        state.used.insert(account.name.clone(), (t / DAY_MS, used + ticket.counted()));
        Ok(())
    }

    fn uncount(&self, account: &Account, ticket: &Ticket, client_id: &str, why: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some((_, used)) = state.used.get_mut(&account.name) {
            *used = (*used - ticket.counted()).max(Decimal::ZERO);
        }
        self.log(json!({
            "t": now_ms(), "account": account.name, "client_id": client_id, "event": "rejected", "usd": -ticket.counted(), "why": why,
        }));
    }

    fn append(&self, line: Value) -> Result<()> {
        let path = self.dir.join("orders.jsonl");
        let mut file = platform::private(std::fs::OpenOptions::new().create(true).append(true)).open(path)?;
        file.write_all(format!("{line}\n").as_bytes())?;
        Ok(file.sync_data()?)
    }

    fn log(&self, line: Value) {
        if let Err(error) = self.append(line) {
            eprintln!("trading: writing the order log: {error:#}");
        }
    }

    // Paper ---------------------------------------------------------------------

    /// Changes a paper account, saving it only if that works.
    fn with_paper<T>(&self, account: &Account, change: impl FnOnce(&mut Paper) -> Result<T>) -> Result<T> {
        let mut state = self.state.lock().unwrap();
        ensure!(state.accounts.contains_key(&account.name), "account {:?} was removed", account.name);
        let mut all = state.paper.clone();
        let paper = all.entry(account.name.clone()).or_insert_with(|| {
            let cash = match account.venue {
                Venue::Hyperliquid => "USDC",
                Venue::Binance => "USDT",
                Venue::Coinbase => "USD",
            };
            Paper { totals: [(cash.to_string(), PAPER_CASH)].into(), ..Default::default() }
        });
        let value = change(paper)?;
        write(&self.dir.join("paper.json"), &all)?;
        state.paper = all;
        Ok(value)
    }

    async fn place_on_paper(self: &Arc<Self>, account: &Account, new: &NewOrder, product: &Product, market: &str) -> Result<Order, Failure> {
        let rejected = |error: anyhow::Error| Failure::Rejected(format!("{error:#}"));
        let snapshot = self.snapshot(market).await.map_err(rejected)?;
        let order = self
            .with_paper(account, |paper| {
                paper.next_id += 1;
                paper.place(new, product, &snapshot, fee(account.venue))
            })
            .map_err(rejected)?;
        if order.status == OrderStatus::Open {
            self.clone().match_later(account.name.clone(), order.clone());
        }
        Ok(order)
    }

    /// Fills a resting paper order once the market trades through its price.
    fn match_later(self: Arc<Self>, name: String, order: Order) {
        tokio::spawn(async move {
            let Ok(mut subscription) = self.venues.subscribe(&order.market).await else { return };
            let Ok(account) = self.account(&name).await else { return };
            loop {
                let reached = subscription.updates.wait_for(|s| {
                    let best = |side: &[Level]| side.first().map(|l| l.price);
                    s.status == FeedStatus::Live
                        && match order.side {
                            Side::Buy => best(&s.asks).is_some_and(|ask| ask <= order.price),
                            Side::Sell => best(&s.bids).is_some_and(|bid| bid >= order.price),
                        }
                });
                // Looks up now and then, to notice a cancelled order.
                match timeout(Duration::from_secs(5), reached).await {
                    Ok(Err(_)) => return,
                    Ok(Ok(_)) => {}
                    Err(_) => {
                        let state = self.state.lock().unwrap();
                        let open = |p: &Paper| p.orders.iter().any(|o| o.id == order.id && o.status == OrderStatus::Open);
                        if state.paper.get(&name).is_some_and(open) { continue } else { return }
                    }
                }
                let filled = self.with_paper(&account, |paper| paper.fill_resting(&order.id, fee(account.venue)));
                match filled {
                    Ok(order) => self.log(json!({ "t": now_ms(), "account": name, "event": "filled", "order": order })),
                    Err(error) => eprintln!("trading: paper order {}: {error:#}", order.id),
                }
                return;
            }
        });
    }
}

/// Roughly what a small account pays. Only paper fills use this.
fn fee(venue: Venue) -> Decimal {
    match venue {
        Venue::Hyperliquid => Decimal::new(45, 5),
        Venue::Binance => Decimal::new(1, 3),
        Venue::Coinbase => Decimal::new(6, 3),
    }
}

fn assets(market: &str) -> (&str, &str) {
    market.split_once(':').map_or(market, |(_, symbol)| symbol).split_once('-').unwrap_or((market, "USD"))
}

impl Paper {
    fn held(&self, asset: &str) -> Decimal {
        let open = self.orders.iter().filter(|o| o.status == OrderStatus::Open);
        open.map(|o| {
            let ((base, quote), left) = (assets(&o.market), o.size - o.filled);
            match o.side {
                Side::Buy if quote == asset => left * o.price,
                Side::Sell if base == asset => left,
                _ => Decimal::ZERO,
            }
        })
        .sum()
    }

    fn balances(&self) -> Vec<Balance> {
        let balance = |(asset, total): (&String, &Decimal)| {
            let held = self.held(asset);
            Balance { asset: asset.clone(), free: (total - held).normalize(), held: held.normalize() }
        };
        self.totals.iter().filter(|(_, total)| !total.is_zero()).map(balance).collect()
    }

    fn place(&mut self, new: &NewOrder, product: &Product, snapshot: &MarketSnapshot, fee: Decimal) -> Result<Order> {
        let mut new = new.clone();
        if is_perpetual(&snapshot.market) {
            self.check_perpetual(&mut new, &snapshot.market)?;
        } else {
            self.check_spot(&new, product)?;
        }
        let levels = if new.side == Side::Buy { &snapshot.asks } else { &snapshot.bids };
        let within = levels.iter().take_while(|l| if new.side == Side::Buy { l.price <= new.price } else { l.price >= new.price });
        let (filled, value) = walk(within, new.size);
        let order = Order {
            id: self.next_id.to_string(),
            market: snapshot.market.clone(),
            side: new.side,
            price: new.price,
            size: new.size,
            filled,
            average: (!filled.is_zero()).then(|| (value / filled).round_dp(8).normalize()),
            status: match (filled == new.size, new.now_or_never) {
                (true, _) => OrderStatus::Filled,
                (false, true) => OrderStatus::Cancelled,
                (false, false) => OrderStatus::Open,
            },
            reduce_only: new.reduce_only,
            t: now_ms(),
        };
        self.settle(&snapshot.market, new.side, filled, value, fee);
        self.orders.push(order.clone());
        Ok(order)
    }

    /// How much an order would shrink what is held, at most.
    fn reducible(&self, market: &str, side: Side) -> Decimal {
        let held = self.positions.get(market).map_or(Decimal::ZERO, |p| p.size);
        (if side == Side::Buy { -held } else { held }).max(Decimal::ZERO)
    }

    fn check_perpetual(&self, new: &mut NewOrder, market: &str) -> Result<()> {
        let reducible = self.reducible(market, new.side);
        if new.reduce_only {
            ensure!(!reducible.is_zero(), "there is no {market} position for this to reduce");
            new.size = new.size.min(reducible);
            return Ok(());
        }
        let held: Decimal = self.positions.values().map(|p| p.size.abs() * p.entry).sum();
        let resting: Decimal = self
            .orders
            .iter()
            .filter(|o| o.status == OrderStatus::Open && !o.reduce_only)
            .map(|o| (o.size - o.filled) * o.price)
            .sum();
        // Closing gives room back, so only what is left over adds to the total.
        let total = held + resting + (new.size - reducible * Decimal::TWO).max(Decimal::ZERO) * new.price;
        let room = self.totals.get("USDC").copied().unwrap_or_default() * PAPER_LEVERAGE;
        ensure!(new.size <= reducible || total <= room, "not enough margin: ${} of positions and orders, and room for ${}", total.round_dp(2), room.round_dp(2));
        Ok(())
    }

    fn check_spot(&self, new: &NewOrder, product: &Product) -> Result<()> {
        let (asset, need) = match new.side {
            Side::Buy => (&product.quote, new.size * new.price),
            Side::Sell => (&product.base, new.size),
        };
        let free = self.totals.get(asset).copied().unwrap_or_default() - self.held(asset);
        ensure!(need <= free, "not enough {asset}: needs {}, has {}", need.normalize(), free.normalize());
        Ok(())
    }

    fn fill_resting(&mut self, id: &str, fee: Decimal) -> Result<Order> {
        let at = self.orders.iter().position(|o| o.id == id && o.status == OrderStatus::Open).context("no longer open")?;
        let mut order = self.orders[at].clone();
        let mut left = order.size - order.filled;
        order.status = OrderStatus::Filled;
        if order.reduce_only && left > self.reducible(&order.market, order.side) {
            // The position shrank in the meantime, so the rest has nothing to do.
            left = self.reducible(&order.market, order.side);
            order.status = OrderStatus::Cancelled;
        }
        let filled = order.filled + left;
        if !left.is_zero() {
            let before = order.average.unwrap_or_default() * order.filled;
            order.average = Some(((before + left * order.price) / filled).round_dp(8).normalize());
        }
        order.filled = filled;
        self.orders[at] = order.clone();
        self.settle(&order.market, order.side, left, left * order.price, fee);
        Ok(order)
    }

    fn settle(&mut self, market: &str, side: Side, size: Decimal, value: Decimal, fee: Decimal) {
        if size.is_zero() {
            return;
        }
        if is_perpetual(market) {
            let signed = if side == Side::Buy { size } else { -size };
            let gain = self.move_position(market, signed, value / size);
            *self.totals.entry("USDC".into()).or_default() += gain - value * fee;
            return;
        }
        // Fees come out of what is received, so a fill can't overdraw.
        let ((base, quote), keep) = (assets(market), Decimal::ONE - fee);
        let (given, gave, got, received) = match side {
            Side::Buy => (quote, value, base, size * keep),
            Side::Sell => (base, size, quote, value * keep),
        };
        *self.totals.entry(given.into()).or_default() -= gave;
        *self.totals.entry(got.into()).or_default() += received;
    }

    /// Adds to a position, shrinks it or turns it around. Returns what closing
    /// part of it made or lost.
    fn move_position(&mut self, market: &str, change: Decimal, price: Decimal) -> Decimal {
        let (held, entry) = self.positions.get(market).map_or((Decimal::ZERO, price), |p| (p.size, p.entry));
        let now = held + change;
        let opposite = held.is_sign_negative() != change.is_sign_negative() && !held.is_zero();
        let closed = if opposite { held.abs().min(change.abs()) } else { Decimal::ZERO };
        let gain = closed * if held.is_sign_negative() { entry - price } else { price - entry };
        let entry = match opposite {
            false => ((held * entry + change * price) / now).round_dp(8).normalize(),
            true if change.abs() > held.abs() => price.round_dp(8).normalize(),
            true => entry,
        };
        if now.is_zero() {
            self.positions.remove(market);
        } else {
            let position = Position { market: market.into(), size: now.normalize(), entry, pnl: None, liquidation: None };
            self.positions.insert(market.into(), position);
        }
        gain
    }
}

/// Bare names are Hyperliquid's, where everything traded here is a perpetual.
fn is_perpetual(market: &str) -> bool {
    !market.contains(':')
}

fn hyperliquid_base(mode: Mode) -> &'static str {
    if mode == Mode::Live { hyperliquid::LIVE } else { hyperliquid::TEST }
}

/// An account without its key, fit to be written to an ordinary file.
fn redacted(account: &Account) -> Account {
    Account { key: None, secret: None, ..account.clone() }
}

/// How much of `size` the levels hold, and what that much is worth.
fn walk<'a>(levels: impl Iterator<Item = &'a Level>, size: Decimal) -> (Decimal, Decimal) {
    let (mut filled, mut value) = (Decimal::ZERO, Decimal::ZERO);
    for level in levels {
        let take = level.size.min(size - filled);
        (filled, value) = (filled + take, value + take * level.price);
    }
    (filled, value)
}

fn info(account: &Account, state: &State) -> AccountInfo {
    AccountInfo {
        name: account.name.clone(),
        venue: account.venue,
        mode: account.mode,
        max_order: account.max_order,
        max_day: account.max_day,
        used_today: used_today(state, &account.name),
    }
}

fn used_today(state: &State, account: &str) -> Decimal {
    let today = now_ms() / DAY_MS;
    state.used.get(account).filter(|(day, _)| *day == today).map_or(Decimal::ZERO, |(_, usd)| *usd)
}

fn within_limits(account: &Account, value: Decimal, used: Decimal) -> Result<()> {
    ensure!(value <= account.max_order, "${value} is over this account's ${} limit per order", account.max_order);
    let left = (account.max_day - used).max(Decimal::ZERO);
    ensure!(value <= left, "${value} is over what is left of this account's ${} daily limit: ${left}", account.max_day);
    Ok(())
}

fn ticket(request: &OrderRequest, account: &Account, product: &Product, snapshot: &MarketSnapshot) -> Result<Ticket> {
    let buy = request.side == Side::Buy;
    let positive = |n: Option<Decimal>| n.is_none_or(|n| n > Decimal::ZERO);
    ensure!(positive(request.usd) && positive(request.size) && positive(request.limit), "amounts and prices must be more than zero");
    let levels = if buy { &snapshot.asks } else { &snapshot.bids };
    let mid = snapshot.mid.context("there is no price right now")?;

    // Never a true market order: a limit that fills now or never can't be
    // filled at a silly price if the book empties in the meantime.
    let worst = match request.limit {
        Some(limit) => round_to(limit, product.price_step, !buy),
        None => round_to(mid * if buy { Decimal::ONE + MAX_SLIP } else { Decimal::ONE - MAX_SLIP }, product.price_step, !buy),
    };
    ensure!(worst > Decimal::ZERO, "the price is below this market's smallest step, {}", product.price_step);
    let wanted = match (request.usd, request.size) {
        (None, Some(size)) => size,
        (Some(usd), None) => match request.limit {
            Some(_) => usd / worst,
            None => {
                // Spend the dollars down the book.
                let (mut left, mut size) = (usd, Decimal::ZERO);
                for level in levels {
                    let take = level.size.min(left / level.price);
                    (left, size) = (left - take * level.price, size + take);
                    if left <= Decimal::ZERO || take < level.size {
                        left = Decimal::ZERO;
                        break;
                    }
                }
                ensure!(left.is_zero(), "the visible book is too thin for ${usd}; use a smaller order or a limit");
                size
            }
        },
        _ => bail!("give either an amount in dollars or a size, not both"),
    };
    let size = round_to(wanted, product.size_step, false);
    ensure!(size >= product.min_size && !size.is_zero(), "too small: the least is {} {}", product.min_size, product.base);
    let price = match request.limit {
        Some(_) => worst,
        None => {
            let within = levels.iter().take_while(|l| if buy { l.price <= worst } else { l.price >= worst });
            let (filled, value) = walk(within, size);
            ensure!(filled == size, "the visible book is too thin within {}% of the middle; use a smaller order or a limit", MAX_SLIP * Decimal::ONE_HUNDRED);
            (value / filled).round_dp(product.price_step.normalize().scale() + 2).normalize()
        }
    };
    // Rounded up, so a limit is never missed by a fraction of a cent. But $100
    // asked for must not turn into $100.01.
    let mut value = round_to(size * price, Decimal::new(1, 2), true);
    if let Some(usd) = request.usd.filter(|usd| value - *usd <= Decimal::new(1, 2)) {
        value = value.min(usd);
    }
    ensure!(value >= product.min_value, "too small: the least is {} {}", product.min_value, product.quote);
    Ok(Ticket {
        account: account.name.clone(),
        mode: account.mode,
        market: snapshot.market.clone(),
        side: request.side,
        size,
        price,
        worst,
        value,
        rests: request.limit.is_some(),
        reduce_only: request.reduce_only,
    })
}

fn client_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    aws_lc_rs::rand::fill(&mut bytes).ok().context("no random numbers")?;
    Ok(format!("ot{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

fn read<T: Default + serde::de::DeserializeOwned>(path: &PathBuf) -> Result<T> {
    match std::fs::read(path) {
        // Only where it went wrong: a parse error can quote what it was reading.
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| anyhow::anyhow!("{} is damaged at line {}", path.display(), error.line())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Readable by this user only, and never half written.
fn write(path: &PathBuf, value: &impl Serialize) -> Result<()> {
    let partial = path.with_extension("json.partial");
    let _ = std::fs::remove_file(&partial);
    let mut file = platform::private(std::fs::OpenOptions::new().create_new(true).write(true)).open(&partial)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.sync_all()?;
    Ok(std::fs::rename(&partial, path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn account() -> Account {
        Account {
            name: "a".into(),
            venue: Venue::Coinbase,
            mode: Mode::Paper,
            locked: false,
            max_order: d("100"),
            max_day: d("250"),
            key: None,
            secret: Some(Secret::new("hunter2".into())),
        }
    }

    fn product() -> Product {
        Product {
            symbol: "BTC-USD".into(),
            base: "BTC".into(),
            quote: "USD".into(),
            price_step: d("0.01"),
            size_step: d("0.0001"),
            min_size: d("0.0001"),
            min_value: d("1"),
            tradable: true,
        }
    }

    fn snapshot() -> MarketSnapshot {
        let side = |levels: &[(&str, &str)]| levels.iter().map(|(p, s)| Level { price: d(p), size: d(s) }).collect();
        MarketSnapshot {
            status: FeedStatus::Live,
            mid: Some(d("100")),
            bids: side(&[("99.9", "0.5"), ("99.5", "1"), ("90", "50")]),
            asks: side(&[("100.1", "0.5"), ("100.5", "1"), ("110", "50")]),
            ..MarketSnapshot::empty("coinbase", "coinbase:BTC-USD")
        }
    }

    fn request(side: Side, usd: Option<&str>, size: Option<&str>, limit: Option<&str>) -> OrderRequest {
        OrderRequest { account: "a".into(), market: "BTC".into(), side, usd: usd.map(d), size: size.map(d), limit: limit.map(d), reduce_only: false }
    }

    fn make(request: OrderRequest) -> Result<Ticket> {
        ticket(&request, &account(), &product(), &snapshot())
    }

    #[test]
    fn dollars_become_a_bounded_size() {
        let t = make(request(Side::Buy, Some("100"), None, None)).unwrap();
        // 0.5 at 100.1, then the rest at 100.5, rounded down to the step.
        assert_eq!((t.size, t.worst, t.rests), (d("0.997"), d("101"), false));
        assert!(t.value <= d("100") && t.value > d("99.9"), "{t:?}");
        let t = make(request(Side::Sell, None, Some("0.5"), None)).unwrap();
        assert_eq!((t.price, t.worst, t.value), (d("99.9"), d("99"), d("49.95")));
        let t = make(request(Side::Buy, Some("50"), None, Some("80.005"))).unwrap();
        assert_eq!((t.size, t.price, t.rests), (d("0.625"), d("80"), true));
    }

    #[test]
    fn bad_orders_are_refused() {
        for (bad, why) in [
            (request(Side::Buy, None, Some("2"), None), "too thin"),
            (request(Side::Buy, Some("99999"), None, None), "too thin"),
            (request(Side::Buy, None, None, None), "either"),
            (request(Side::Buy, Some("1"), Some("1"), None), "either"),
            (request(Side::Buy, Some("-5"), None, None), "more than zero"),
            (request(Side::Buy, Some("0.001"), None, None), "too small"),
            (request(Side::Sell, None, Some("0.005"), None), "too small"),
        ] {
            let error = make(bad).unwrap_err().to_string();
            assert!(error.contains(why), "{error:?} should mention {why:?}");
        }
    }

    #[test]
    fn limits_count_the_whole_day() {
        let account = account();
        assert!(within_limits(&account, d("100"), d("150")).is_ok());
        assert!(within_limits(&account, d("100.01"), d("0")).is_err());
        assert!(within_limits(&account, d("100"), d("150.01")).is_err());
    }

    #[test]
    fn paper_money_is_conserved() {
        let mut paper = Paper { totals: [("USD".to_string(), d("1000"))].into(), ..Default::default() };
        let new = |side, size: &str, price: &str, now_or_never| NewOrder { client_id: "x".into(), side, size: d(size), price: d(price), now_or_never, reduce_only: false };
        let bought = paper.place(&new(Side::Buy, "1", "101", true), &product(), &snapshot(), d("0.01")).unwrap();
        assert_eq!((bought.status, bought.average), (OrderStatus::Filled, Some(d("100.3"))));
        assert_eq!((paper.totals["USD"], paper.totals["BTC"]), (d("899.7"), d("0.99")));

        // A resting order sets its money aside, and what it holds can't be spent twice.
        paper.next_id = 7;
        let resting = paper.place(&new(Side::Buy, "10", "80", false), &product(), &snapshot(), d("0.01")).unwrap();
        assert_eq!(resting.status, OrderStatus::Open);
        assert_eq!(paper.balances().iter().find(|b| b.asset == "USD").unwrap().free, d("99.7"));
        assert!(paper.place(&new(Side::Buy, "1", "100", false), &product(), &snapshot(), d("0")).is_err());
        assert!(paper.place(&new(Side::Sell, "2", "99", true), &product(), &snapshot(), d("0")).is_err());
        paper.fill_resting("7", d("0.01")).unwrap();
        assert!(paper.fill_resting("7", d("0.01")).is_err());
        assert_eq!((paper.totals["USD"], paper.totals["BTC"]), (d("99.7"), d("10.89")));
    }

    #[test]
    fn paper_perpetuals_go_long_short_and_flat() {
        let market = MarketSnapshot { market: "BTC".into(), ..snapshot() };
        let mut paper = Paper { totals: [("USDC".to_string(), d("100"))].into(), ..Default::default() };
        let new = |side, size: &str, price: &str, now_or_never, reduce_only| {
            NewOrder { client_id: "x".into(), side, size: d(size), price: d(price), now_or_never, reduce_only }
        };
        assert!(paper.place(&new(Side::Buy, "0.1", "101", true, true), &product(), &market, d("0")).is_err(), "nothing to reduce");
        assert!(paper.place(&new(Side::Buy, "5", "101", true, false), &product(), &market, d("0")).is_err(), "over 5x");
        paper.place(&new(Side::Buy, "0.5", "101", true, false), &product(), &market, d("0")).unwrap();
        assert_eq!((paper.positions["BTC"].size, paper.positions["BTC"].entry), (d("0.5"), d("100.1")));
        // Sells 0.5 to close at 99.9 and 0.5 to go short at 99.5: 99.7 on average.
        paper.place(&new(Side::Sell, "1", "99", true, false), &product(), &market, d("0")).unwrap();
        assert_eq!((paper.positions["BTC"].size, paper.positions["BTC"].entry), (d("-0.5"), d("99.7")));
        assert_eq!(paper.totals["USDC"], d("99.8"));
        // More than is held only closes what is held.
        let closed = paper.place(&new(Side::Buy, "9", "101", true, true), &product(), &market, d("0.01")).unwrap();
        assert_eq!((closed.filled, paper.positions.len()), (d("0.5"), 0));
        assert_eq!(paper.totals["USDC"], d("99.0995"));

        // Reduce-only that rests must not open anything once the position is gone.
        paper.next_id = 9;
        paper.place(&new(Side::Buy, "0.2", "101", true, false), &product(), &market, d("0")).unwrap();
        paper.next_id = 10;
        paper.place(&new(Side::Sell, "0.2", "120", false, true), &product(), &market, d("0")).unwrap();
        paper.place(&new(Side::Sell, "0.2", "99", true, true), &product(), &market, d("0")).unwrap();
        assert_eq!(paper.fill_resting("10", d("0")).unwrap().status, OrderStatus::Cancelled);
        assert!(paper.positions.is_empty());
    }

    #[tokio::test]
    async fn keys_and_limits_live_in_the_vault() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = std::env::temp_dir().join(format!("opentrade-vault-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = Account { mode: Mode::Live, locked: true, key: Some("k".into()), ..account() };
        vault::save(&dir, "a", serde_json::to_vec(&real).unwrap()).await.unwrap();
        // Someone raised the limit in the file, and called it paper.
        let tampered = Account { max_order: d("999999"), mode: Mode::Paper, ..redacted(&real) };
        write(&dir.join("accounts.json"), &BTreeMap::from([("a", tampered)])).unwrap();
        assert!(!std::fs::read_to_string(dir.join("accounts.json")).unwrap().contains("hunter2"));

        let (venue, _) = crate::hyperliquid::Hyperliquid::spawn();
        let trading = Trading::load_from(dir.clone(), Venues::new(venue).unwrap()).unwrap();
        let found = trading.account("a").await.unwrap();
        assert_eq!((found.max_order, found.mode, found.secret.unwrap().expose()), (d("100"), Mode::Live, "hunter2"));
        assert_eq!(trading.accounts()[0].max_order, d("100"));
        trading.remove("a").await.unwrap();
        assert!(vault::load(&dir, "a").await.is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn secrets_stay_out_of_what_clients_see() {
        let account = account();
        assert!(!format!("{account:?}").contains("hunter2"));
        let shown = serde_json::to_string(&info(&account, &State::default())).unwrap();
        assert!(!shown.contains("hunter2") && !shown.contains("secret"));
    }
}
