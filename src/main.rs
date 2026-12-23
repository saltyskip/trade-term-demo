mod daemon;
mod hyperliquid;
mod model;
mod news;
mod protocol;
mod views;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use model::{FeedStatus, Interval, MarketSnapshot};
use rust_decimal::Decimal;
use views::{Change, Kind, PriceLevel, View};
use protocol::{Request, Response, home, socket_path};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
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
    Markets,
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
    /// Create and change views, the saved charts and lists that panes show.
    #[command(subcommand)]
    View(ViewCmd),
    /// Stream the data for a set of views. For programs that display them:
    /// requests go in on stdin, starting with {"op":"open","views":["ID"]}.
    Attach,
    /// Run the daemon in the foreground.
    Daemon,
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
        Cmd::Markets => {
            let response = request(&Request::Markets).await?;
            if cli.json {
                return print_json(&response);
            }
            let Response::Markets { markets } = response else { bail!("unexpected reply") };
            println!("{}", markets.join("\n"));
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
                    if s.status == FeedStatus::Live && s.stats.mark.is_some() {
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
    if UnixStream::connect(socket_path()).await.is_ok() {
        println!("already running");
        return Ok(());
    }
    std::fs::create_dir_all(home())?;
    let log_path = home().join("opentraded.log");
    let log = std::fs::File::create(&log_path)?;
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("daemon").current_dir("/").stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    // Its own session, so closing the terminal or Rex pane doesn't take it down.
    unsafe {
        command.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let child = command.spawn()?;
    for _ in 0..50 {
        if UnixStream::connect(socket_path()).await.is_ok() {
            println!("started, pid {}", child.id());
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    bail!("the daemon did not start; see {}", log_path.display())
}

struct Client {
    lines: Lines<BufReader<OwnedReadHalf>>,
    /// Held open: the daemon treats end of input as the client leaving.
    write: OwnedWriteHalf,
}

impl Client {
    async fn open(request: &Request) -> Result<Self> {
        let stream = UnixStream::connect(socket_path())
            .await
            .context("the daemon is not running; start it with `opentrade start`")?;
        let (read, mut write) = stream.into_split();
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        write.write_all(&line).await?;
        Ok(Self { lines: BufReader::new(read).lines(), write: write })
    }

    async fn next(&mut self) -> Result<Response> {
        let line = self.lines.next_line().await?.context("the daemon closed the connection")?;
        match serde_json::from_str(&line)? {
            Response::Error { message } => bail!(message),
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
