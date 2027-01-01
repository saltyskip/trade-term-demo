mod binance;
mod cex;
mod coinbase;
mod daemon;
mod hyperliquid;
mod hyperliquid_orders;
mod model;
mod news;
mod platform;
mod protocol;
mod trading;
mod vault;
mod venues;
mod views;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use model::{FeedStatus, Interval, MarketSnapshot};
use rust_decimal::Decimal;
use trading::{Account, AccountInfo, Holdings, Mode, Order, OrderRequest, OrderStatus, Secret, Side, Ticket, Venue};
use views::{Change, Kind, PriceLevel, View};
use platform::Connection;
use protocol::{Request, Response, home};
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
use tokio::time::{sleep, timeout};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
    /// Print JSON, one object per line.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start the daemon in the background.
    Start,
    /// Stop the daemon.
    Stop,
    /// Show the daemon, its venue connections and who is subscribed.
    Status,
    /// List the markets you can watch.
    Markets {
        /// hyperliquid, binance or coinbase.
        #[arg(long)]
        venue: Option<String>,
    },
    /// Print one live snapshot of a market.
    Quote {
        market: String,
        #[arg(long, default_value_t = 5)]
        depth: usize,
    },
    /// Stream a market until interrupted.
    Watch {
        market: String,
        #[arg(long, default_value_t = 5)]
        depth: usize,
    },
    /// Stream a market's candles: all of them, then each change.
    Candles {
        market: String,
        #[arg(long, value_enum, default_value = "5m")]
        interval: Interval,
    },
    /// Stream a market's trades, starting with recent ones.
    Trades { market: String },
    /// Compare one asset's live price across venues.
    Spread {
        /// Such as BTC.
        asset: String,
    },
    /// Add, list and remove exchange accounts.
    #[command(subcommand)]
    Account(AccountCmd),
    /// Show an account's balances and open orders.
    Balances { account: Option<String> },
    /// Buy on an exchange. Shows what will happen and asks first.
    Buy(OrderArgs),
    /// Sell on an exchange. Shows what will happen and asks first.
    Sell(OrderArgs),
    /// Close a perpetual position at once. Not held back by the limits.
    Close {
        market: String,
        #[arg(long)]
        account: Option<String>,
        /// Don't ask.
        #[arg(long)]
        yes: bool,
    },
    /// Cancel an open order.
    Cancel {
        id: String,
        #[arg(long)]
        account: Option<String>,
    },
    /// Create and change views, the saved charts and lists that panes show.
    #[command(subcommand)]
    View(ViewCmd),
    /// Stream the data for a set of views. For programs that display them:
    /// requests go in on stdin, starting with {"op":"open","views":["ID"]}.
    Attach,
    /// Run the daemon in the foreground.
    Daemon,
}

#[derive(clap::Args)]
struct OrderArgs {
    /// Such as BTC, or BTC-USD for a particular spot market.
    market: String,
    /// How much, in dollars.
    #[arg(long, conflicts_with = "size", required_unless_present = "size")]
    usd: Option<Decimal>,
    /// How much, in units of the asset.
    #[arg(long)]
    size: Option<Decimal>,
    /// Wait for this price. Without it, the order fills now, within 1% of the
    /// middle, and whatever can't is cancelled.
    #[arg(long)]
    limit: Option<Decimal>,
    /// Not needed if there is only one.
    #[arg(long)]
    account: Option<String>,
    /// Only shrink a position, never open one. For perpetuals.
    #[arg(long)]
    reduce_only: bool,
    /// Only show what would happen.
    #[arg(long, conflicts_with = "yes")]
    preview: bool,
    /// Don't ask.
    #[arg(long)]
    yes: bool,
}

#[derive(Subcommand)]
enum AccountCmd {
    /// List the accounts and their limits.
    #[command(alias = "ls")]
    List,
    /// Add an account. Asks for the API key unless given a file.
    Add {
        name: String,
        #[arg(long, value_enum)]
        venue: Venue,
        /// paper: pretend money, no key. test: the exchange's test system.
        /// live: real money.
        #[arg(long, value_enum, default_value = "paper")]
        mode: Mode,
        /// The most one order can be worth, in dollars.
        #[arg(long, default_value = "100")]
        max_order: Decimal,
        /// The most that can be ordered in a day (UTC), in dollars.
        #[arg(long, default_value = "500")]
        max_day: Decimal,
        /// JSON with the key, such as the file Coinbase gives you.
        #[arg(long)]
        key_file: Option<std::path::PathBuf>,
    },
    /// Remove an account and forget its key. Orders on the exchange stay.
    #[command(alias = "remove")]
    Rm { name: String },
}

#[derive(Subcommand)]
enum ViewCmd {
    /// List the views.
    #[command(alias = "ls")]
    List,
    /// Create a view.
    New {
        id: String,
        #[arg(long, value_enum, default_value = "candles")]
        kind: Kind,
        /// One market, or several separated by commas.
        #[arg(long, value_delimiter = ',', required = true)]
        market: Vec<String>,
        #[arg(long, value_enum, default_value = "5m")]
        interval: Interval,
        /// Any of ema:N, sma:N, bb:N, rsi:N, vwap, macd and vp (volume by
        /// price), separated by commas.
        #[arg(long, value_delimiter = ',')]
        indicators: Vec<String>,
        /// Order book price step: 1, 2, 5, 10, 100 or 1000 times the finest.
        #[arg(long, default_value_t = 1)]
        grouping: u16,
        /// Other markets to overlay as percentage change.
        #[arg(long, value_delimiter = ',')]
        compare: Vec<String>,
    },
    /// Change a view. Every pane showing it follows.
    Set {
        id: String,
        #[arg(long, value_enum)]
        kind: Option<Kind>,
        #[arg(long, value_delimiter = ',')]
        market: Option<Vec<String>>,
        #[arg(long, value_enum)]
        interval: Option<Interval>,
        /// Replaces the whole list. Pass "" for none.
        #[arg(long, value_delimiter = ',')]
        indicators: Option<Vec<String>>,
        #[arg(long)]
        grouping: Option<u16>,
        /// Replaces the whole list. Pass "" for none.
        #[arg(long, value_delimiter = ',')]
        compare: Option<Vec<String>>,
    },
    /// Mark a price on a view, or remove the mark.
    Level {
        id: String,
        price: Decimal,
        #[arg(long, default_value = "")]
        label: String,
        #[arg(long)]
        remove: bool,
    },
    /// Delete a view.
    Rm { id: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Cmd::Daemon => daemon::run().await,
        Cmd::Start => start().await,
        Cmd::Stop => {
            request(&Request::Stop).await?;
            println!("stopped");
            Ok(())
        }
        Cmd::Status => {
            let response = request(&Request::Status).await?;
            if cli.json {
                return print_json(&response);
            }
            let Response::Status { pid, uptime_secs, providers } = response else { bail!("unexpected reply") };
            println!("daemon  pid {pid}, up {uptime_secs}s");
            for p in providers {
                let state = if p.connected { "connected" } else { "idle" };
                println!("{}  {state}, {} connection(s) opened", p.provider, p.connections_opened);
                if !p.candles.is_empty() {
                    println!("  candles: {}", p.candles.join(", "));
                }
                for f in p.feeds {
                    println!("  {:<8} {:?}, {} subscriber(s)", f.market, f.status, f.subscribers);
                }
            }
            Ok(())
        }
        Cmd::Markets { venue } => {
            let response = request(&Request::Markets { venue }).await?;
            if cli.json {
                return print_json(&response);
            }
            let Response::Markets { markets } = response else { bail!("unexpected reply") };
            println!("{}", markets.join("\n"));
            Ok(())
        }
        Cmd::Spread { asset } => spread(&asset, cli.json).await,
        Cmd::Account(command) => {
            let Response::Accounts { accounts, .. } = request(&match command {
                AccountCmd::List => Request::Accounts { tag: None },
                AccountCmd::Rm { name } => Request::AccountRemove { name },
                AccountCmd::Add { name, venue, mode, max_order, max_day, key_file } => {
                    let (key, secret) = read_key(venue, mode, key_file)?.unzip();
                    Request::AccountAdd { account: Account { name, venue, mode, max_order, max_day, locked: false, key, secret } }
                }
            })
            .await?
            else {
                bail!("unexpected reply")
            };
            if cli.json {
                return print_json(&accounts);
            }
            accounts.iter().for_each(print_account);
            Ok(())
        }
        Cmd::Balances { account } => {
            let response = request(&Request::Account { name: pick_account(account).await?, tag: None }).await?;
            if cli.json {
                return print_json(&response);
            }
            let Response::Account { holdings: Holdings { account, balances, orders, positions }, .. } = response else { bail!("unexpected reply") };
            print_account(&account);
            for b in balances {
                println!("  {:<8} {}{}", b.asset, b.free, if b.held.is_zero() { String::new() } else { format!("  ({} held)", b.held) });
            }
            for p in positions {
                let pnl = p.pnl.map_or(String::new(), |pnl| format!(", ${pnl} so far"));
                let liquidation = p.liquidation.map_or(String::new(), |price| format!(", liquidated at {price}"));
                let side = if p.size.is_sign_negative() { "short" } else { "long" };
                println!("  {side} {} {} from {}{pnl}{liquidation}", p.size.abs(), p.market, p.entry);
            }
            orders.iter().for_each(print_order);
            Ok(())
        }
        Cmd::Buy(args) => order(Side::Buy, args, cli.json).await,
        Cmd::Sell(args) => order(Side::Sell, args, cli.json).await,
        Cmd::Close { market, account, yes } => {
            let account = pick_account(account).await?;
            let response = request(&Request::Account { name: account.clone(), tag: None }).await?;
            let Response::Account { holdings, .. } = response else { bail!("unexpected reply") };
            let position = holdings.positions.into_iter().find(|p| p.market.eq_ignore_ascii_case(&market));
            let position = position.with_context(|| format!("{account} has no {market} position"))?;
            let order = OrderRequest {
                account,
                market: position.market,
                side: if position.size.is_sign_negative() { Side::Buy } else { Side::Sell },
                usd: None,
                size: Some(position.size.abs()),
                limit: None,
                reduce_only: true,
            };
            submit(order, false, yes, cli.json).await
        }
        Cmd::Cancel { id, account } => {
            let response = request(&Request::Cancel { account: pick_account(account).await?, id, tag: None }).await?;
            if cli.json {
                return print_json(&response);
            }
            println!("cancelled");
            Ok(())
        }
        Cmd::Candles { market, interval } => {
            let mut stream = Client::open(&Request::Candles { market, interval }).await?;
            loop {
                print_json(&stream.next().await?)?;
            }
        }
        Cmd::Trades { market } => {
            let mut stream = Client::open(&Request::Trades { market }).await?;
            loop {
                print_json(&stream.next().await?)?;
            }
        }
        Cmd::View(command) => {
            let some = |list: Vec<String>| list.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>();
            let response = request(&match command {
                ViewCmd::List => Request::ViewList,
                ViewCmd::New { id, kind, market, interval, indicators, grouping, compare } => Request::ViewCreate {
                    view: View {
                        id,
                        kind,
                        markets: some(market),
                        interval,
                        indicators: some(indicators),
                        grouping,
                        levels: vec![],
                        compare: some(compare),
                    },
                },
                ViewCmd::Set { id, kind, market, interval, indicators, grouping, compare } => Request::ViewChange {
                    id,
                    change: Change {
                        kind,
                        markets: market.map(some),
                        interval,
                        indicators: indicators.map(some),
                        grouping,
                        compare: compare.map(some),
                        levels: None,
                    },
                },
                ViewCmd::Level { id, price, label, remove } => {
                    let Response::Views { views } = request(&Request::ViewList).await? else { bail!("unexpected reply") };
                    let view = views.into_iter().find(|v| v.id == id).with_context(|| format!("no view {id:?}"))?;
                    let mut levels = view.levels;
                    levels.retain(|level| level.price != price);
                    if !remove {
                        levels.push(PriceLevel { price, label });
                    }
                    Request::ViewChange { id, change: Change { levels: Some(levels), ..Default::default() } }
                }
                ViewCmd::Rm { id } => Request::ViewRemove { id },
            })
            .await?;
            if cli.json {
                return print_json(&response);
            }
            let views = match response {
                Response::Views { views } => views,
                Response::View { view } => vec![view],
                _ => bail!("unexpected reply"),
            };
            for v in views {
                println!("{:<14} {:<10} {:<4} {}  {}", v.id, format!("{:?}", v.kind).to_lowercase(), v.interval.name(), v.markets.join(","), v.indicators.join(","));
            }
            Ok(())
        }
        Cmd::Attach => {
            // Leave with `exit`, never by returning: a read of stdin that is
            // still waiting would keep the process alive, and whoever is
            // showing the data would go on showing it.
            let error = attach().await.err();
            if let Some(error) = &error {
                eprintln!("Error: {error:#}");
            }
            std::process::exit(error.is_some().into())
        }
        Cmd::Quote { market, depth } => {
            let mut stream = Client::open(&Request::Watch { market, depth }).await?;
            let snapshot = timeout(Duration::from_secs(10), async {
                loop {
                    let s = stream.snapshot().await?;
                    check_market(&s)?;
                    // Wait for the book and the stats, which arrive separately.
                    if s.status == FeedStatus::Live && (s.stats.mark.is_some() || s.stats.prev_day.is_some()) {
                        return anyhow::Ok(s);
                    }
                }
            })
            .await
            .context("no live price within 10 seconds")??;
            if cli.json { print_json(&snapshot) } else { print_quote(&snapshot) }
        }
        Cmd::Watch { market, depth } => {
            let mut stream = Client::open(&Request::Watch { market, depth }).await?;
            loop {
                let s = stream.snapshot().await?;
                if cli.json { print_json(&s)? } else { print_quote(&s)? }
                check_market(&s)?;
            }
        }
    }
}

async fn pick_account(name: Option<String>) -> Result<String> {
    if let Some(name) = name {
        return Ok(name);
    }
    let Response::Accounts { accounts, .. } = request(&Request::Accounts { tag: None }).await? else { bail!("unexpected reply") };
    match &accounts[..] {
        [] => bail!("no accounts yet; try `opentrade account add paper --venue hyperliquid`"),
        [only] => Ok(only.name.clone()),
        many => bail!("which account? pass one of: {}", many.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")),
    }
}

/// Never from the command line, where other programs and the shell's history
/// would see it.
fn read_key(venue: Venue, mode: Mode, file: Option<std::path::PathBuf>) -> Result<Option<(String, Secret)>> {
    if let Some(path) = file {
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let json: serde_json::Value = serde_json::from_slice(&bytes).ok().context("the key file is not JSON")?;
        let field = |names: &[&str]| names.iter().find_map(|name| json[*name].as_str()).map(String::from);
        let key = match field(&["name", "key", "apiKey", "id"]) {
            // Its owner is looked up from the private key.
            None if venue == Venue::Hyperliquid => String::new(),
            key => key.context("the key file has no `name` or `key`")?,
        };
        let secret = field(&["privateKey", "secret", "secretKey", "apiSecret"]).context("the key file has no `privateKey` or `secret`")?;
        return Ok(Some((key, Secret::new(secret))));
    }
    if mode == Mode::Paper || mode == Mode::Test && venue == Venue::Coinbase {
        return Ok(None);
    }
    let ask = |prompt: &str| anyhow::Ok(rpassword::prompt_password(prompt).context("no terminal to ask for the key; use --key-file")?.trim().to_string());
    if venue == Venue::Hyperliquid {
        let secret = ask("API wallet private key, from app.hyperliquid.xyz/API (not shown): ")?;
        return Ok(Some((String::new(), Secret::new(secret))));
    }
    let (key, secret) = (ask("API key: ")?, ask("Secret (not shown): ")?);
    Ok(Some((key, Secret::new(secret))))
}

fn print_account(a: &AccountInfo) {
    println!(
        "{}  {} {}  ${} per order, ${} of ${} used today",
        a.name,
        a.venue.name(),
        format!("{:?}", a.mode).to_lowercase(),
        a.max_order,
        a.used_today.normalize(),
        a.max_day
    );
}

fn print_order(o: &Order) {
    let average = o.average.map_or(String::new(), |price| format!(" at {price}"));
    println!(
        "  {} {} {} {} @ {}  {:?}, {} filled{average}",
        o.id,
        o.side.name(),
        o.size,
        o.market,
        o.price,
        o.status,
        o.filled
    );
}

fn describe(t: &Ticket) -> String {
    let how = if t.rests { format!("resting at {}", t.price) } else { format!("about {} each, never past {}", t.price, t.worst) };
    let kind = if t.reduce_only { ", only to reduce" } else { "" };
    let money = match t.mode {
        Mode::Live => "REAL MONEY",
        Mode::Test => "test system",
        Mode::Paper => "paper",
    };
    format!("{} {} {} for ${} before fees ({how}{kind}) on {} [{money}]", t.side.name(), t.size, t.market, t.value, t.account)
}

async fn order(side: Side, args: OrderArgs, json: bool) -> Result<()> {
    let order = OrderRequest {
        account: pick_account(args.account).await?,
        market: args.market,
        side,
        usd: args.usd,
        size: args.size,
        limit: args.limit,
        reduce_only: args.reduce_only,
    };
    submit(order, args.preview, args.yes, json).await
}

async fn submit(order: OrderRequest, preview: bool, yes: bool, json: bool) -> Result<()> {
    use std::io::{IsTerminal, Write};
    if !yes {
        let Response::Ticket { ticket, .. } = request(&Request::Preview { order: order.clone(), tag: None }).await? else {
            bail!("unexpected reply")
        };
        if json { print_json(&ticket)? } else { println!("{}", describe(&ticket)) }
        if preview {
            return Ok(());
        }
        if !std::io::stdin().is_terminal() {
            bail!("nothing was ordered; pass --yes to place it");
        }
        eprint!("Place it? [y/N] ");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !answer.trim().eq_ignore_ascii_case("y") {
            bail!("nothing was ordered");
        }
    }
    let Response::Order { order, .. } = request(&Request::Place { order, tag: None }).await? else { bail!("unexpected reply") };
    if json { print_json(&order)? } else { print_order(&order) }
    if order.status == OrderStatus::Unknown {
        eprintln!("The exchange took the order but hasn't said what became of it. Check the account.");
    }
    Ok(())
}

async fn first_live(market: String) -> Result<MarketSnapshot> {
    let mut stream = Client::open(&Request::Watch { market: market.clone(), depth: 1 }).await?;
    timeout(Duration::from_secs(10), async {
        loop {
            let s = stream.snapshot().await?;
            check_market(&s)?;
            if s.status == FeedStatus::Live && !s.bids.is_empty() && !s.asks.is_empty() {
                return anyhow::Ok(s);
            }
        }
    })
    .await
    .with_context(|| format!("no live price for {market} within 10 seconds"))?
}

async fn spread(asset: &str, json: bool) -> Result<()> {
    let upper = asset.to_uppercase();
    let markets = [asset.to_string(), format!("binance:{upper}-USDT"), format!("coinbase:{upper}-USD")];
    let mut live = vec![];
    for (market, result) in markets.iter().zip(futures_util::future::join_all(markets.iter().cloned().map(first_live)).await) {
        match result {
            Ok(snapshot) => live.push(snapshot),
            Err(error) => eprintln!("{market}: {error:#}"),
        }
    }
    let low = live.iter().min_by_key(|s| s.asks[0].price).context("no venue has a live price")?;
    let high = live.iter().max_by_key(|s| s.bids[0].price).context("no venue has a live price")?;
    let (ask, bid) = (low.asks[0].price, high.bids[0].price);
    let gap = ((bid - ask) / ask * Decimal::from(10_000)).round_dp(2);
    if json {
        let quotes: Vec<_> = live.iter().map(|s| serde_json::json!({ "market": s.market, "bid": s.bids[0], "ask": s.asks[0] })).collect();
        return print_json(&serde_json::json!({
            "quotes": quotes, "buy": low.market, "sell": high.market, "gap_bps_before_fees": gap,
        }));
    }
    for s in &live {
        println!("{:<20} bid {:<14} ask {}", s.market, s.bids[0].price, s.asks[0].price);
    }
    println!("best: buy {} at {ask}, sell {} at {bid}: {gap} bps before fees", low.market, high.market);
    println!("A bare ticker is a perpetual, and USDT is not exactly a dollar, so part of any gap is not profit.");
    Ok(())
}

async fn attach() -> Result<()> {
    use std::io::Write;
    let mut client = Client::open(&Request::Attach).await?;
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            line = client.lines.next_line() => {
                writeln!(std::io::stdout(), "{}", line?.context("the daemon closed the connection")?)?;
            }
            line = input.next_line() => match line? {
                Some(line) => client.write.write_all(format!("{line}\n").as_bytes()).await?,
                None => return Ok(()),
            },
        }
    }
}

fn check_market(s: &MarketSnapshot) -> Result<()> {
    if s.status == FeedStatus::UnknownMarket {
        bail!("{} does not list {:?}; see `opentrade markets`", s.provider, s.market);
    }
    Ok(())
}

fn print_quote(s: &MarketSnapshot) -> Result<()> {
    use std::io::Write;
    let show = |d: Option<rust_decimal::Decimal>| d.map_or("-".into(), |d| d.normalize().to_string());
    writeln!(
        std::io::stdout(),
        "{} {:?}  mid {}  bid {}  ask {}  mark {}",
        s.market,
        s.status,
        show(s.mid),
        show(s.bids.first().map(|l| l.price)),
        show(s.asks.first().map(|l| l.price)),
        show(s.stats.mark),
    )?;
    Ok(())
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    use std::io::Write;
    writeln!(std::io::stdout(), "{}", serde_json::to_string(value)?)?;
    Ok(())
}

async fn start() -> Result<()> {
    if platform::connect().await.is_ok() {
        println!("already running");
        return Ok(());
    }
    std::fs::create_dir_all(home())?;
    let log_path = home().join("opentraded.log");
    let log = std::fs::File::create(&log_path)?;
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("daemon").current_dir("/").stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    platform::detach(&mut command);
    let child = command.spawn()?;
    for _ in 0..50 {
        if platform::connect().await.is_ok() {
            println!("started, pid {}", child.id());
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    bail!("the daemon did not start; see {}", log_path.display())
}

struct Client {
    lines: Lines<BufReader<ReadHalf<Connection>>>,
    /// Held open: the daemon treats end of input as the client leaving.
    write: WriteHalf<Connection>,
}

impl Client {
    async fn open(request: &Request) -> Result<Self> {
        let stream = platform::connect()
            .await
            .context("the daemon is not running; start it with `opentrade start`")?;
        let (read, mut write) = tokio::io::split(stream);
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        write.write_all(&line).await?;
        Ok(Self { lines: BufReader::new(read).lines(), write: write })
    }

    async fn next(&mut self) -> Result<Response> {
        let line = self.lines.next_line().await?.context("the daemon closed the connection")?;
        match serde_json::from_str(&line)? {
            Response::Error { message, .. } => bail!(message),
            response => Ok(response),
        }
    }

    async fn snapshot(&mut self) -> Result<MarketSnapshot> {
        match self.next().await? {
            Response::Market(snapshot) => Ok(snapshot),
            other => bail!("unexpected reply: {other:?}"),
        }
    }
}

async fn request(request: &Request) -> Result<Response> {
    Client::open(request).await?.next().await
}
