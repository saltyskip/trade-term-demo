//! Newline-delimited JSON over a Unix socket, or a named pipe on Windows. One request per connection;
//! `watch`, `candles` and `attach` answer with a stream, everything else with
//! one line. An attached client keeps sending: `open` says which views it is
//! showing, and it may edit views on the same connection.
use crate::model::{Candles, GroupedBook, Interval, MarketSnapshot, News, ProviderStatus, Trade};
use crate::trading::{Account, AccountInfo, Holdings, Order, OrderRequest, Ticket};
use crate::views::{Change, View};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Status,
    Markets {
        #[serde(default)]
        venue: Option<String>,
    },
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
    Accounts { #[serde(default)] tag: Option<u64> },
    AccountAdd { account: Account },
    AccountRemove { name: String },
    /// Balances and open orders. A `tag` comes back on the reply, for clients
    /// with more than one request on the go.
    Account { name: String, #[serde(default)] tag: Option<u64> },
    /// Says what an order would do, without placing it.
    Preview { order: OrderRequest, #[serde(default)] tag: Option<u64> },
    Place { order: OrderRequest, #[serde(default)] tag: Option<u64> },
    Cancel { account: String, id: String, #[serde(default)] tag: Option<u64> },
    Stop,
}

impl Request {
    pub fn is_trading(&self) -> bool {
        use Request::*;
        matches!(self, Accounts { .. } | AccountAdd { .. } | AccountRemove { .. } | Account { .. } | Preview { .. } | Place { .. } | Cancel { .. })
    }

    pub fn tag(&self) -> Option<u64> {
        match self {
            Self::Accounts { tag } | Self::Account { tag, .. } | Self::Preview { tag, .. } | Self::Place { tag, .. } | Self::Cancel { tag, .. } => *tag,
            _ => None,
        }
    }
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
    Accounts { accounts: Vec<AccountInfo>, #[serde(default)] tag: Option<u64> },
    Account { #[serde(flatten)] holdings: Holdings, tag: Option<u64> },
    Ticket { ticket: Ticket, tag: Option<u64> },
    Order { order: Order, tag: Option<u64> },
    Cancelled { id: String, tag: Option<u64> },
    Error { message: String, #[serde(default)] tag: Option<u64> },
}

impl Response {
    pub fn error(error: &anyhow::Error, tag: Option<u64>) -> Self {
        Self::Error { message: format!("{error:#}"), tag }
    }
}

/// `OPENTRADE_HOME`, else `~/.opentrade`.
pub fn home() -> PathBuf {
    std::env::var_os("OPENTRADE_HOME").map(PathBuf::from).unwrap_or_else(|| {
        std::env::home_dir().expect("there is no home folder").join(".opentrade")
    })
}
