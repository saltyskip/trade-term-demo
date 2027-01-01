//! Views: named, saved descriptions of what someone is looking at. A view says
//! which markets, interval and indicators. It never says where it is placed,
//! how big it is or how it is drawn; that belongs to whatever displays it.
use crate::model::Interval;
use rust_decimal::Decimal;
use crate::protocol::home;
use crate::venues::canonical;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Price, recent candles and order book.
    Market,
    Candles,
    Depth,
    Watchlist,
    /// Headlines about the markets.
    News,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct View {
    pub id: String,
    pub kind: Kind,
    pub markets: Vec<String>,
    pub interval: Interval,
    /// See `validate` for the ones there are.
    #[serde(default)]
    pub indicators: Vec<String>,
    /// Order book price step, as a multiple of the finest one.
    #[serde(default = "finest")]
    pub grouping: u16,
    #[serde(default)]
    pub levels: Vec<PriceLevel>,
    /// Other markets to draw as percentage change over the same candles.
    #[serde(default)]
    pub compare: Vec<String>,
}

fn finest() -> u16 {
    1
}

/// A price worth marking, such as support or an entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PriceLevel {
    pub price: Decimal,
    #[serde(default)]
    pub label: String,
}

/// Fields left out stay as they are.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Change {
    pub kind: Option<Kind>,
    pub markets: Option<Vec<String>>,
    pub interval: Option<Interval>,
    pub indicators: Option<Vec<String>>,
    pub grouping: Option<u16>,
    pub levels: Option<Vec<PriceLevel>>,
    pub compare: Option<Vec<String>>,
}

pub type Views = BTreeMap<String, View>;

pub struct Store {
    path: PathBuf,
    views: watch::Sender<Views>,
}

impl Store {
    pub fn load() -> Result<Self> {
        let path = home().join("views.json");
        let views = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Views::new(),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self { path, views: watch::channel(views).0 })
    }

    pub fn subscribe(&self) -> watch::Receiver<Views> {
        self.views.subscribe()
    }

    pub fn list(&self) -> Vec<View> {
        self.views.borrow().values().cloned().collect()
    }

    pub fn create(&self, mut view: View) -> Result<View> {
        self.edit(|views| {
            ensure!(!views.contains_key(&view.id), "view {:?} already exists", view.id);
            let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            ensure!(!view.id.is_empty() && view.id.chars().all(ok), "a view ID is letters, digits, - and _");
            tidy(&mut view);
            validate(&view)?;
            views.insert(view.id.clone(), view.clone());
            Ok(view)
        })
    }

    pub fn change(&self, id: &str, change: Change) -> Result<View> {
        self.edit(|views| {
            let mut view = views.get(id).with_context(|| format!("no view {id:?}"))?.clone();
            view.kind = change.kind.unwrap_or(view.kind);
            view.markets = change.markets.unwrap_or(view.markets);
            view.interval = change.interval.unwrap_or(view.interval);
            view.indicators = change.indicators.unwrap_or(view.indicators);
            view.grouping = change.grouping.unwrap_or(view.grouping);
            view.levels = change.levels.unwrap_or(view.levels);
            view.compare = change.compare.unwrap_or(view.compare);
            tidy(&mut view);
            validate(&view)?;
            views.insert(id.into(), view.clone());
            Ok(view)
        })
    }

    pub fn remove(&self, id: &str) -> Result<View> {
        self.edit(|views| views.remove(id).with_context(|| format!("no view {id:?}")))
    }

    /// Applies an edit only once it is safely on disk.
    fn edit<T>(&self, edit: impl FnOnce(&mut Views) -> Result<T>) -> Result<T> {
        let mut result = Err(anyhow::anyhow!("not run"));
        self.views.send_if_modified(|current| {
            let mut next = current.clone();
            result = edit(&mut next).and_then(|value| {
                let partial = self.path.with_extension("json.partial");
                std::fs::write(&partial, serde_json::to_vec_pretty(&next)?)?;
                std::fs::rename(&partial, &self.path)?;
                Ok(value)
            });
            let changed = result.is_ok() && *current != next;
            if changed {
                *current = next;
            }
            changed
        });
        result
    }
}

fn tidy(view: &mut View) {
    for market in view.markets.iter_mut().chain(&mut view.compare) {
        *market = canonical(market);
    }
}

fn validate(view: &View) -> Result<()> {
    for market in view.markets.iter().chain(&view.compare) {
        let venue = market.split_once(':').map(|(venue, _)| venue);
        ensure!(matches!(venue, None | Some("binance" | "coinbase")), "no venue {:?}; use binance:BTC-USDT, coinbase:BTC-USD or a bare Hyperliquid ticker", venue.unwrap_or_default());
    }
    ensure!(!view.markets.is_empty(), "a view needs at least one market");
    ensure!(view.markets.len() <= 50, "a view shows at most 50 markets");
    for indicator in &view.indicators {
        match indicator.split_once(':') {
            None if ["vwap", "macd", "vp"].contains(&indicator.as_str()) => {}
            Some(("ema" | "sma" | "bb" | "rsi", n)) if n.parse::<u32>().is_ok_and(|n| (2..=200).contains(&n)) => {}
            _ => bail!("unknown indicator {indicator:?}; use ema:N, sma:N, bb:N, rsi:N (N from 2 to 200), vwap, macd or vp"),
        }
    }
    ensure!(view.indicators.len() <= 8, "a view has at most 8 indicators");
    ensure!([1, 2, 5, 10, 100, 1000].contains(&view.grouping), "grouping is 1, 2, 5, 10, 100 or 1000");
    ensure!(view.levels.len() <= 30, "a view has at most 30 levels");
    ensure!(view.compare.len() <= 4, "a view compares at most 4 markets");
    for level in &view.levels {
        ensure!(level.price > Decimal::ZERO, "a level's price must be more than zero");
        ensure!(level.label.chars().count() <= 24, "a level's label is at most 24 characters");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_are_checked_and_saved() {
        let path = std::env::temp_dir().join(format!("opentrade-views-{}.json", std::process::id()));
        let store = Store { path: path.clone(), views: watch::channel(Views::new()).0 };
        let view = View {
            id: "eth".into(),
            kind: Kind::Candles,
            markets: vec!["ETH".into()],
            interval: Interval::M5,
            indicators: vec!["ema:20".into()],
            grouping: 1,
            levels: vec![],
            compare: vec![],
        };
        store.create(view.clone()).unwrap();
        assert!(store.create(view).is_err());
        let bad = Change { indicators: Some(vec!["rsi".into()]), ..Default::default() };
        assert!(store.change("eth", bad).is_err());
        store.change("eth", Change { interval: Some(Interval::H1), ..Default::default() }).unwrap();
        let saved: Views = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["eth"].interval, Interval::H1);
        assert_eq!(saved["eth"].indicators, ["ema:20"]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn views_saved_before_levels_existed_still_load() {
        let old = r#"{"id":"eth","kind":"candles","markets":["ETH"],"interval":"5m"}"#;
        let view: View = serde_json::from_str(old).unwrap();
        assert_eq!((view.grouping, view.levels.len()), (1, 0));
        validate(&view).unwrap();
    }
}
