//! Venue-neutral types. Nothing here may mention a presentation layer.
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedStatus {
    /// Subscribed, but no book has arrived yet.
    Connecting,
    Live,
    /// Connected, but the venue has gone quiet. Do not trade on these prices.
    Stale,
    /// The venue connection dropped. The data is the last that was seen.
    Disconnected,
    /// The venue does not list this market.
    UnknownMarket,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Level {
    pub price: Decimal,
    pub size: Decimal,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MarketStats {
    pub mark: Option<Decimal>,
    pub oracle: Option<Decimal>,
    pub prev_day: Option<Decimal>,
    pub day_volume_usd: Option<Decimal>,
    /// In units of the base asset.
    pub open_interest: Option<Decimal>,
    /// Hourly rate, as a fraction.
    pub funding: Option<Decimal>,
    /// When funding is next paid, in Unix milliseconds.
    pub next_funding_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketSnapshot {
    pub provider: String,
    pub market: String,
    pub status: FeedStatus,
    pub mid: Option<Decimal>,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
    pub stats: MarketStats,
    /// Venue timestamp of the book, in Unix milliseconds.
    pub venue_time_ms: Option<u64>,
    /// When this machine received the book, in Unix milliseconds.
    pub received_ms: Option<u64>,
}

impl MarketSnapshot {
    pub fn empty(provider: &str, market: &str) -> Self {
        Self {
            provider: provider.into(),
            market: market.into(),
            status: FeedStatus::Connecting,
            mid: None,
            bids: vec![],
            asks: vec![],
            stats: MarketStats::default(),
            venue_time_ms: None,
            received_ms: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, clap::ValueEnum)]
pub enum Interval {
    #[serde(rename = "1m")]
    #[value(name = "1m")]
    M1,
    #[serde(rename = "5m")]
    #[value(name = "5m")]
    M5,
    #[serde(rename = "15m")]
    #[value(name = "15m")]
    M15,
    #[serde(rename = "1h")]
    #[value(name = "1h")]
    H1,
    #[serde(rename = "4h")]
    #[value(name = "4h")]
    H4,
    #[serde(rename = "1d")]
    #[value(name = "1d")]
    D1,
}

impl Interval {
    pub fn name(self) -> &'static str {
        match self {
            Self::M1 => "1m",
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::H1 => "1h",
            Self::H4 => "4h",
            Self::D1 => "1d",
        }
    }

    pub fn millis(self) -> u64 {
        60_000
            * match self {
                Self::M1 => 1,
                Self::M5 => 5,
                Self::M15 => 15,
                Self::H1 => 60,
                Self::H4 => 240,
                Self::D1 => 1440,
            }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candle {
    /// Open time, in Unix milliseconds.
    pub t: u64,
    pub o: Decimal,
    pub h: Decimal,
    pub l: Decimal,
    pub c: Decimal,
    /// In units of the base asset.
    pub v: Decimal,
}

/// Oldest first. The last candle is still forming.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candles {
    pub market: String,
    pub interval: Interval,
    pub candles: Vec<Candle>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Trade {
    pub id: u64,
    /// Unix milliseconds.
    pub t: u64,
    pub price: Decimal,
    pub size: Decimal,
    /// Whether the buyer crossed the spread.
    pub buy: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Article {
    /// When it was published, in Unix milliseconds.
    pub t: u64,
    pub title: String,
    pub source: String,
    pub url: String,
}

/// Newest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct News {
    pub market: String,
    pub articles: Vec<Article>,
    /// Why the last poll fell short, if it did.
    pub problem: Option<String>,
}

/// An order book with prices rounded into wider steps.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GroupedBook {
    pub market: String,
    pub grouping: u16,
    pub status: FeedStatus,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub provider: String,
    pub capabilities: Vec<String>,
    pub connected: bool,
    /// How many times a venue connection has been opened since the daemon started.
    pub connections_opened: u64,
    pub feeds: Vec<FeedInfo>,
    /// Candle series being streamed, such as `ETH 5m`.
    pub candles: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FeedInfo {
    pub market: String,
    pub subscribers: usize,
    pub status: FeedStatus,
}
