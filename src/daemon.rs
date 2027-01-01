use crate::hyperliquid::Hyperliquid;
use crate::model::{Candle, Candles, GroupedBook, Interval, Trade};
use crate::news::Headlines;
use crate::trading::Trading;
use crate::venues::{Tape, Venues, canonical};
use crate::platform::{self, Listener, ServerConnection};
use crate::protocol::{Request, Response, home};
use crate::views::{Kind, Store, View};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;

const MAX_REQUEST: u64 = 64 * 1024;

struct Daemon {
    venues: Venues,
    trading: Arc<Trading>,
    news: Headlines,
    views: Store,
    started: Instant,
    stop: Notify,
}

pub async fn run() -> Result<()> {
    platform::private_dir(&home())?;

    // The lock, not the socket file, decides who is the daemon.
    let lock = std::fs::File::create(home().join("opentraded.lock"))?;
    if lock.try_lock().is_err() {
        bail!("the daemon is already running");
    }
    let mut listener = Listener::bind()?;

    rustls::crypto::aws_lc_rs::default_provider().install_default().ok().context("setting up TLS")?;
    let (hyperliquid, mut venue_task) = Hyperliquid::spawn();
    let venues = Venues::new(hyperliquid)?;
    let daemon = Arc::new(Daemon {
        trading: Trading::load(venues.clone())?,
        venues,
        news: Headlines::new()?,
        views: Store::load()?,
        started: Instant::now(),
        stop: Notify::new(),
    });
    let mut terminated = std::pin::pin!(platform::terminated());
    eprintln!("listening in {}", home().display());
    loop {
        tokio::select! {
            connection = listener.accept() => {
                let stream = connection?;
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    // A client hanging up mid-reply is routine, not an error.
                    let _ = daemon.serve(stream).await;
                });
            }
            ended = &mut venue_task => {
                // Better no daemon than one that accepts clients it can't serve.
                bail!("the hyperliquid task ended: {ended:?}");
            }
            _ = daemon.stop.notified() => break,
            _ = &mut terminated => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    Ok(())
}

impl Daemon {
    async fn serve(self: Arc<Self>, stream: ServerConnection) -> Result<()> {
        let (read, mut write) = tokio::io::split(stream);
        let mut read = BufReader::new(read);
        let mut line = String::new();
        (&mut read).take(MAX_REQUEST).read_line(&mut line).await?;
        let request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => return send(&mut write, &Response::error(&error.into(), None)).await,
        };
        if let Err(error) = self.serve_request(request, read, &mut write).await {
            // Nothing to be done if the client is the reason it failed.
            send(&mut write, &Response::error(&error, None)).await?;
        }
        Ok(())
    }

    async fn serve_request(self: Arc<Self>, request: Request, mut read: BufReader<ReadHalf<ServerConnection>>, write: &mut WriteHalf<ServerConnection>) -> Result<()> {
        match request {
            Request::Status => {
                let status = Response::Status {
                    pid: std::process::id(),
                    uptime_secs: self.started.elapsed().as_secs(),
                    providers: self.venues.status().await?,
                };
                send(write, &status).await
            }
            Request::Markets { venue } => {
                let response = match self.venues.markets(venue.as_deref()).await {
                    Ok(markets) => Response::Markets { markets },
                    Err(error) => Response::error(&error, None),
                };
                send(write, &response).await
            }
            Request::Stop => {
                send(write, &Response::Stopping).await?;
                self.stop.notify_one();
                Ok(())
            }
            Request::Candles { market, interval } => {
                let mut subscription = self.venues.candles(&canonical(&market), interval).await?;
                let mut sent = vec![];
                loop {
                    let changes = changed_candles(&mut sent, &subscription.updates.borrow_and_update());
                    if let Some(changes) = changes {
                        send(write, &Response::Candles(changes)).await?;
                    }
                    let mut end = [0u8; 1];
                    tokio::select! {
                        changed = subscription.updates.changed() => changed?,
                        _ = read.read(&mut end) => return Ok(()),
                    }
                }
            }
            Request::Trades { market } => {
                let market = canonical(&market);
                let mut subscription = self.venues.trades(&market).await?;
                let mut seen = None;
                loop {
                    let response = new_trades(&mut seen, &market, &subscription.updates.borrow_and_update());
                    if let Some(response) = response {
                        send(write, &response).await?;
                    }
                    let mut end = [0u8; 1];
                    tokio::select! {
                        changed = subscription.updates.changed() => changed?,
                        _ = read.read(&mut end) => return Ok(()),
                    }
                }
            }
            Request::Attach => self.attach(read, write).await,
            Request::Watch { market, depth } => {
                let mut subscription = self.venues.subscribe(&canonical(&market)).await?;
                let mut end = [0u8; 1];
                loop {
                    // A slow client skips to the newest snapshot instead of queueing.
                    let mut snapshot = subscription.updates.borrow_and_update().clone();
                    snapshot.bids.truncate(depth);
                    snapshot.asks.truncate(depth);
                    send(write, &Response::Market(snapshot)).await?;
                    tokio::select! {
                        changed = subscription.updates.changed() => changed?,
                        // Notice a closed client even when the market is quiet.
                        _ = read.read(&mut end) => return Ok(()),
                    }
                }
            }
            request => {
                let response = self.answer(request).await;
                send(write, &response).await
            }
        }
    }
}

/// What changed since the last call, or `None` if nothing did.
fn changed_candles(sent: &mut Vec<Candle>, now: &Candles) -> Option<Candles> {
    let candles: Vec<_> = now
        .candles
        .iter()
        .filter(|c| sent.binary_search_by_key(&c.t, |s| s.t).map_or(true, |i| sent[i] != **c))
        .cloned()
        .collect();
    *sent = now.candles.clone();
    (!candles.is_empty()).then(|| Candles { candles, ..now.clone() })
}

/// The trades since the last call. `seen` counts the ones already returned.
fn new_trades(seen: &mut Option<u64>, market: &str, tape: &Tape) -> Option<Response> {
    let count = (tape.total - seen.unwrap_or(0)).min(tape.trades.len() as u64) as usize;
    if count == 0 {
        return None;
    }
    let trades: Vec<Trade> = tape.trades.range(tape.trades.len() - count..).cloned().collect();
    let reset = seen.replace(tape.total).is_none();
    Some(Response::Trades { market: market.into(), reset, trades })
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Need {
    Market(String),
    Candles(String, Interval),
    Trades(String),
    Book(String, u16),
    News(String),
}

fn needs(view: &View) -> Vec<Need> {
    let mut needs = vec![];
    for market in &view.markets {
        if view.kind == Kind::News {
            needs.push(Need::News(market.clone()));
            continue;
        }
        needs.push(Need::Market(market.clone()));
        if view.kind != Kind::Depth {
            needs.push(Need::Candles(market.clone(), view.interval));
        }
        if matches!(view.kind, Kind::Candles | Kind::Market) {
            // For the 24-hour range and yesterday's high and low.
            needs.push(Need::Candles(market.clone(), Interval::M15));
            needs.extend(view.compare.iter().map(|other| Need::Candles(other.clone(), view.interval)));
        }
        if view.kind == Kind::Market {
            needs.push(Need::Trades(market.clone()));
        }
        if matches!(view.kind, Kind::Market | Kind::Depth) && view.grouping > 1 {
            needs.push(Need::Book(market.clone(), view.grouping));
        }
    }
    needs
}

/// Stops the task when dropped, which releases its feed.
struct Forwarder(AbortHandle);

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Daemon {
    async fn answer(&self, request: Request) -> Response {
        let tag = request.tag();
        let result = if request.is_trading() { self.trade(request).await } else { self.edit_views(request) };
        result.unwrap_or_else(|error| Response::error(&error, tag))
    }

    async fn trade(&self, request: Request) -> Result<Response> {
        Ok(match request {
            Request::Accounts { tag } => Response::Accounts { accounts: self.trading.accounts(), tag },
            Request::AccountAdd { account } => Response::Accounts { accounts: vec![self.trading.add(account).await?], tag: None },
            Request::AccountRemove { name } => Response::Accounts { accounts: vec![self.trading.remove(&name).await?], tag: None },
            Request::Account { name, tag } => {
                Response::Account { holdings: self.trading.look(&name).await?, tag }
            }
            Request::Preview { order, tag } => Response::Ticket { ticket: self.trading.preview(&order).await?, tag },
            Request::Place { order, tag } => Response::Order { order: self.trading.place(&order).await?, tag },
            Request::Cancel { account, id, tag } => {
                self.trading.cancel(&account, &id).await?;
                Response::Cancelled { id, tag }
            }
            _ => bail!("that request is not valid here"),
        })
    }

    fn edit_views(&self, request: Request) -> Result<Response> {
        Ok(match request {
            Request::ViewList => Response::Views { views: self.views.list() },
            Request::ViewCreate { view } => Response::View { view: self.views.create(view)? },
            Request::ViewChange { id, change } => Response::View { view: self.views.change(&id, change)? },
            Request::ViewRemove { id } => Response::View { view: self.views.remove(&id)? },
            _ => bail!("that request is not valid here"),
        })
    }

    /// One connection that carries every view a client is showing. The client
    /// sends `open` whenever that set changes, and gets the view list plus the
    /// data those views need. Views that share a market share its messages.
    async fn attach(self: Arc<Self>, read: BufReader<ReadHalf<ServerConnection>>, write: &mut WriteHalf<ServerConnection>) -> Result<()> {
        // Small, so a slow client gets the newest data rather than a backlog.
        let (tx, mut rx) = mpsc::channel::<Response>(16);
        let mut lines = read.lines();
        let mut views = self.views.subscribe();
        views.mark_changed();
        let mut open: Vec<String> = vec![];
        let mut forwarders: HashMap<Need, Forwarder> = HashMap::new();
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Some(line) = line? else { return Ok(()) };
                    let result = match serde_json::from_str(&line) {
                        Ok(Request::Open { views }) => { open = views; Ok(()) }
                        Ok(Request::History { market, interval, from_ms }) => {
                            self.venues.load_history(&market, interval, from_ms)
                        }
                        // An exchange can take seconds; the data mustn't wait for it.
                        Ok(request) if request.is_trading() => {
                            let (daemon, tx) = (self.clone(), tx.clone());
                            tokio::spawn(async move { drop(tx.send(daemon.answer(request).await).await) });
                            Ok(())
                        }
                        // The change itself comes back through `views`.
                        Ok(request) => self.edit_views(request).map(drop),
                        Err(error) => Err(error.into()),
                    };
                    if let Err(error) = result {
                        send(write, &Response::error(&error, None)).await?;
                    }
                }
                changed = views.changed() => {
                    changed?;
                    let list = views.borrow_and_update().values().cloned().collect();
                    send(write, &Response::Views { views: list }).await?;
                }
                Some(response) = rx.recv() => { send(write, &response).await?; continue }
            }
            let needed: Vec<Need> = {
                let views = views.borrow();
                open.iter().filter_map(|id| views.get(id)).flat_map(needs).collect()
            };
            forwarders.retain(|need, _| needed.contains(need));
            for need in needed {
                forwarders.entry(need.clone()).or_insert_with(|| {
                    let (daemon, tx) = (self.clone(), tx.clone());
                    Forwarder(tokio::spawn(async move { drop(daemon.forward(need, tx).await) }).abort_handle())
                });
            }
        }
    }

    async fn forward(&self, need: Need, tx: mpsc::Sender<Response>) -> Result<()> {
        match need {
            Need::Market(market) => {
                let mut subscription = self.venues.subscribe(&market).await?;
                loop {
                    let snapshot = subscription.updates.borrow_and_update().clone();
                    tx.send(Response::Market(snapshot)).await?;
                    subscription.updates.changed().await?;
                }
            }
            Need::Candles(market, interval) => {
                let mut subscription = self.venues.candles(&market, interval).await?;
                let mut sent = vec![];
                loop {
                    let changes = changed_candles(&mut sent, &subscription.updates.borrow_and_update());
                    // In pieces, so a client never has to parse one huge line.
                    for piece in changes.iter().flat_map(|c| c.candles.chunks(500)) {
                        let candles = piece.to_vec();
                        tx.send(Response::Candles(Candles { market: market.clone(), interval, candles })).await?;
                    }
                    subscription.updates.changed().await?;
                }
            }
            Need::Trades(market) => {
                let mut subscription = self.venues.trades(&market).await?;
                let mut seen = None;
                loop {
                    let response = new_trades(&mut seen, &market, &subscription.updates.borrow_and_update());
                    if let Some(response) = response {
                        tx.send(response).await?;
                    }
                    subscription.updates.changed().await?;
                }
            }
            Need::News(market) => {
                let topic = self.news.subscribe(&market);
                let mut updates = topic.updates.clone();
                loop {
                    let news = updates.borrow_and_update().clone();
                    // Nothing yet, rather than nothing found.
                    if !news.articles.is_empty() || news.problem.is_some() {
                        tx.send(Response::News(news)).await?;
                    }
                    updates.changed().await?;
                }
            }
            Need::Book(market, grouping) => {
                let mut subscription = self.venues.grouped_book(&market, grouping).await?;
                loop {
                    let s = subscription.updates.borrow_and_update().clone();
                    let book = GroupedBook { market: s.market, grouping, status: s.status, bids: s.bids, asks: s.asks };
                    tx.send(Response::Book(book)).await?;
                    subscription.updates.changed().await?;
                }
            }
        }
    }
}

async fn send(write: &mut WriteHalf<ServerConnection>, response: &Response) -> Result<()> {
    let mut line = serde_json::to_vec(response)?;
    line.push(b'\n');
    Ok(write.write_all(&line).await?)
}
