//! Which venue a market belongs to. `BTC` is a Hyperliquid perpetual;
//! `binance:BTC-USDT` and `coinbase:BTC-USD` are spot markets elsewhere. Clients
//! use these names everywhere and never talk to a venue directly.
use crate::cex::{Cex, Exchange};
use crate::hyperliquid::Hyperliquid;
use crate::model::{Candles, Interval, MarketSnapshot, ProviderStatus, Trade};
use anyhow::{Result, bail};
use std::any::Any;
use std::collections::VecDeque;
use tokio::sync::watch;

/// Recent trades, oldest first.
#[derive(Clone, Debug, Default)]
pub struct Tape {
    pub trades: VecDeque<Trade>,
    /// How many trades there have ever been, so a reader can tell which are new.
    pub total: u64,
}

impl Tape {
    /// Adds a trade unless it is already here: resubscribing replays some.
    pub fn add(&mut self, trade: Trade, keep: usize) -> bool {
        if self.trades.iter().any(|known| known.id == trade.id) {
            return false;
        }
        self.trades.push_back(trade);
        self.total += 1;
        if self.trades.len() > keep {
            self.trades.pop_front();
        }
        true
    }
}

/// A live feed. Dropping it lets go of the upstream subscription.
pub struct Subscription<T> {
    pub updates: watch::Receiver<T>,
    pub _release: Option<Box<dyn Any + Send + Sync>>,
}

#[derive(Clone)]
pub struct Venues {
    hyperliquid: Hyperliquid,
    binance: Cex,
    coinbase: Cex,
}

enum Route<'a> {
    Hyperliquid(&'a str),
    Cex(&'a Cex, &'a str),
}

impl Venues {
    pub fn new(hyperliquid: Hyperliquid) -> Result<Self> {
        Ok(Self { hyperliquid, binance: Cex::new(Exchange::Binance)?, coinbase: Cex::new(Exchange::Coinbase)? })
    }

    pub fn cex(&self, exchange: Exchange) -> &Cex {
        match exchange {
            Exchange::Binance => &self.binance,
            Exchange::Coinbase => &self.coinbase,
        }
    }

    fn route<'a>(&'a self, market: &'a str) -> Result<Route<'a>> {
        Ok(match market.split_once(':') {
            None => Route::Hyperliquid(market),
            Some(("binance", symbol)) => Route::Cex(&self.binance, symbol),
            Some(("coinbase", symbol)) => Route::Cex(&self.coinbase, symbol),
            Some((venue, _)) => bail!("no venue {venue:?}; use binance:BTC-USDT, coinbase:BTC-USD or a bare Hyperliquid ticker"),
        })
    }

    pub async fn subscribe(&self, market: &str) -> Result<Subscription<MarketSnapshot>> {
        match self.route(market)? {
            Route::Hyperliquid(market) => self.hyperliquid.subscribe(market).await,
            Route::Cex(cex, symbol) => Ok(cex.book(symbol, 1)),
        }
    }

    pub async fn grouped_book(&self, market: &str, grouping: u16) -> Result<Subscription<MarketSnapshot>> {
        match self.route(market)? {
            Route::Hyperliquid(market) => self.hyperliquid.grouped_book(market, grouping).await,
            Route::Cex(cex, symbol) => Ok(cex.book(symbol, grouping)),
        }
    }

    pub async fn trades(&self, market: &str) -> Result<Subscription<Tape>> {
        match self.route(market)? {
            Route::Hyperliquid(market) => self.hyperliquid.trades(market).await,
            Route::Cex(cex, symbol) => Ok(cex.trades(symbol)),
        }
    }

    pub async fn candles(&self, market: &str, interval: Interval) -> Result<Subscription<Candles>> {
        match self.route(market)? {
            Route::Hyperliquid(market) => self.hyperliquid.candles(market, interval).await,
            Route::Cex(cex, symbol) => Ok(cex.candles(symbol, interval)),
        }
    }

    /// Loads older candles for a series someone is subscribed to.
    pub fn load_history(&self, market: &str, interval: Interval, from_ms: u64) -> Result<()> {
        match self.route(market)? {
            Route::Hyperliquid(market) => self.hyperliquid.load_history(market.into(), interval, from_ms),
            Route::Cex(cex, symbol) => {
                cex.load_history(symbol, interval, from_ms);
                Ok(())
            }
        }
    }

    pub async fn status(&self) -> Result<Vec<ProviderStatus>> {
        Ok(vec![self.hyperliquid.status().await?, self.binance.status(), self.coinbase.status()])
    }

    pub async fn markets(&self, venue: Option<&str>) -> Result<Vec<String>> {
        match venue {
            None | Some("hyperliquid") => self.hyperliquid.markets().await,
            Some("binance") => self.binance.markets().await,
            Some("coinbase") => self.coinbase.markets().await,
            Some(venue) => bail!("no venue {venue:?}; there is hyperliquid, binance and coinbase"),
        }
    }
}

/// One spelling per market, so panes and feeds that mean the same thing share.
pub fn canonical(market: &str) -> String {
    match market.split_once(':') {
        Some((venue, symbol)) if venue.eq_ignore_ascii_case("hyperliquid") => symbol.into(),
        Some((venue, symbol)) => format!("{}:{}", venue.to_ascii_lowercase(), symbol.to_ascii_uppercase()),
        // Hyperliquid has names like kPEPE, where case matters.
        None => market.into(),
    }
}

/// `BTC` for `BTC`, `binance:BTC-USDT` and `coinbase:BTC-USD`.
pub fn base_asset(market: &str) -> &str {
    let Some((_, symbol)) = market.split_once(':') else { return market };
    symbol.split('-').next().unwrap_or(symbol)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn market_names_have_one_spelling() {
        assert_eq!(canonical("Binance:btc-usdt"), "binance:BTC-USDT");
        assert_eq!(canonical("hyperliquid:kPEPE"), "kPEPE");
        assert_eq!(canonical("kPEPE"), "kPEPE");
        assert_eq!((base_asset("coinbase:ETH-USD"), base_asset("ETH")), ("ETH", "ETH"));
    }
}
