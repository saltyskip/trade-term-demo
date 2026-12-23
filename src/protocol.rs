//! Newline-delimited JSON over a Unix socket. One request per connection;
//! `watch`, `candles` and `attach` answer with a stream, everything else with
//! one line. An attached client keeps sending: `open` says which views it is
//! showing, and it may edit views on the same connection.
use crate::model::{Candles, GroupedBook, Interval, MarketSnapshot, News, ProviderStatus, Trade};
use crate::views::{Change, View};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Status,
    Markets,
    Watch { market: String, depth: usize },
    Candles { market: String, interval: Interval },
    Trades { market: String },
    ViewList,
    ViewCreate { view: View },
    ViewChange { id: String, change: Change },
    ViewRemove { id: String },
    Attach,
    /// Only after `attach`. Replaces the set of views the client is showing.
    Open { views: Vec<String> },
    /// Only after `attach`. Loads candles back to `from_ms` for a series that is
    /// showing; they arrive as ordinary `candles` messages.
    History { market: String, interval: Interval, from_ms: u64 },
    Stop,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Status { pid: u32, uptime_secs: u64, providers: Vec<ProviderStatus> },
    Markets { markets: Vec<String> },
    Market(MarketSnapshot),
    /// The first message for a series is all of it. Later ones hold only the
    /// candles that are new or changed, to be merged by `t`.
    Candles(Candles),
    /// Oldest first. `reset` means forget earlier trades for this market.
    Trades { market: String, reset: bool, trades: Vec<Trade> },
    Book(GroupedBook),
    News(News),
    Views { views: Vec<View> },
    View { view: View },
    Stopping,
    Error { message: String },
}

/// `OPENTRADE_HOME`, else `~/.opentrade`.
pub fn home() -> PathBuf {
    std::env::var_os("OPENTRADE_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").expect("HOME is not set")).join(".opentrade")
    })
}

pub fn socket_path() -> PathBuf {
    home().join("opentraded.sock")
}
