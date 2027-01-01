//! Binance spot. Market data comes from its public-only hosts, which can't trade.
use crate::cex::{Event, Failure, Product, Topic, decimal, now_ms, send};
use crate::model::{Candle, Interval, Level, Trade};
use crate::trading::{Balance, NewOrder, Order, OrderStatus, Secret, Side};
use anyhow::{Context, Result, ensure};
use aws_lc_rs::hmac;
use reqwest::Method;
use rust_decimal::Decimal;
use serde_json::{Value, json};

pub const STREAM: &str = "wss://data-stream.binance.vision/ws";
const DATA: &str = "https://data-api.binance.vision/api/v3";
pub const LIVE: &str = "https://api.binance.com";
pub const TEST: &str = "https://testnet.binance.vision";

/// `BTC-USDT` here is `BTCUSDT` there.
fn code(symbol: &str) -> String {
    symbol.replace('-', "")
}

async fn get(http: &reqwest::Client, path: &str, query: &[(&str, String)]) -> Result<Value> {
    let url = reqwest::Url::parse_with_params(&format!("{DATA}/{path}"), query)?;
    send(http.get(url)).await.with_context(|| format!("asking for {path}"))
}

pub async fn products(http: &reqwest::Client) -> Result<Vec<Product>> {
    let info = get(http, "exchangeInfo", &[("permissions", "SPOT".into())]).await?;
    Ok(info["symbols"].as_array().context("the market list is missing")?.iter().filter_map(product).collect())
}

fn product(symbol: &Value) -> Option<Product> {
    let (base, quote) = (symbol["baseAsset"].as_str()?, symbol["quoteAsset"].as_str()?);
    let filter = |kind: &str, name: &str| {
        let filters = symbol["filters"].as_array()?;
        decimal(&filters.iter().find(|f| f["filterType"] == kind)?[name])
    };
    Some(Product {
        symbol: format!("{base}-{quote}"),
        base: base.into(),
        quote: quote.into(),
        price_step: filter("PRICE_FILTER", "tickSize")?,
        size_step: filter("LOT_SIZE", "stepSize")?,
        min_size: filter("LOT_SIZE", "minQty")?,
        min_value: filter("NOTIONAL", "minNotional").unwrap_or_default(),
        tradable: symbol["status"] == "TRADING",
    })
}

pub fn subscribe(symbol: &str, topic: Topic) -> Vec<Value> {
    let code = code(symbol).to_lowercase();
    let streams = match topic {
        Topic::Book => vec![format!("{code}@depth@100ms"), format!("{code}@ticker")],
        Topic::Trades => vec![format!("{code}@aggTrade")],
        Topic::Candles(interval) => vec![format!("{code}@kline_{}", interval.name())],
    };
    vec![json!({ "method": "SUBSCRIBE", "params": streams, "id": 1 })]
}

pub fn events(message: &Value) -> Result<Vec<Event>> {
    ensure!(message["error"].is_null() && message["code"].is_null(), "the venue reported: {message}");
    Ok(vec![match message["e"].as_str() {
        Some("depthUpdate") => Event::Diff {
            ids: Some((message["U"].as_u64().context("no first ID")?, message["u"].as_u64().context("no last ID")?)),
            levels: [levels(&message["b"])?, levels(&message["a"])?],
        },
        Some("24hrTicker") => {
            Event::Stats { prev_day: decimal(&message["o"]), day_volume_usd: decimal(&message["q"]) }
        }
        Some("aggTrade") => Event::Trades { replay: false, trades: vec![trade(message)?] },
        Some("kline") => {
            let k = &message["k"];
            let field = |name: &str| decimal(&k[name]).with_context(|| format!("a candle has no {name}"));
            Event::Candle(Candle {
                t: k["t"].as_u64().context("a candle has no time")?,
                o: field("o")?,
                h: field("h")?,
                l: field("l")?,
                c: field("c")?,
                v: field("v")?,
            })
        }
        _ => return Ok(vec![]),
    }])
}

fn trade(value: &Value) -> Result<Trade> {
    Ok(Trade {
        id: value["a"].as_u64().context("a trade has no ID")?,
        t: value["T"].as_u64().context("a trade has no time")?,
        price: decimal(&value["p"]).context("a trade has no price")?,
        size: decimal(&value["q"]).context("a trade has no size")?,
        // `m`: the buyer was the maker, so the seller crossed the spread.
        buy: value["m"] == false,
    })
}

fn levels(value: &Value) -> Result<Vec<Level>> {
    let level = |l: &Value| Some(Level { price: decimal(&l[0])?, size: decimal(&l[1])? });
    value.as_array().context("a book side is not a list")?.iter().map(|l| level(l).context("a bad level")).collect()
}

/// The book, and the last update it includes.
pub async fn book(http: &reqwest::Client, symbol: &str) -> Result<([Vec<Level>; 2], u64)> {
    let book = get(http, "depth", &[("symbol", code(symbol)), ("limit", "5000".into())]).await?;
    Ok(([levels(&book["bids"])?, levels(&book["asks"])?], book["lastUpdateId"].as_u64().context("the book has no ID")?))
}

pub async fn recent_trades(http: &reqwest::Client, symbol: &str) -> Result<Vec<Trade>> {
    let trades = get(http, "aggTrades", &[("symbol", code(symbol)), ("limit", "300".into())]).await?;
    trades.as_array().context("trades are not a list")?.iter().map(trade).collect()
}

pub async fn candles(http: &reqwest::Client, symbol: &str, interval: Interval, from: u64, to: u64) -> Result<Vec<Candle>> {
    let query = [
        ("symbol", code(symbol)),
        ("interval", interval.name().into()),
        ("startTime", from.to_string()),
        ("endTime", to.to_string()),
        ("limit", "1000".into()),
    ];
    let rows = get(http, "klines", &query).await?;
    let candle = |r: &Value| {
        Some(Candle { t: r[0].as_u64()?, o: decimal(&r[1])?, h: decimal(&r[2])?, l: decimal(&r[3])?, c: decimal(&r[4])?, v: decimal(&r[5])? })
    };
    rows.as_array().context("candles are not a list")?.iter().map(|r| candle(r).context("a bad candle")).collect()
}

/// Signed requests for one account.
pub struct Client<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
    pub key: &'a str,
    pub secret: &'a Secret,
}

impl Client<'_> {
    async fn call(&self, method: Method, path: &str, params: &[(&str, String)]) -> Result<Value, Failure> {
        let mut query = params.to_vec();
        query.push(("recvWindow", "5000".into()));
        query.push(("timestamp", now_ms().to_string()));
        let bad = |error: &dyn std::fmt::Display| Failure::Rejected(error.to_string());
        let mut url = reqwest::Url::parse_with_params(&format!("{}{path}", self.base), &query).map_err(|e| bad(&e))?;
        let signature = sign(self.secret.expose(), url.query().unwrap_or_default());
        url.query_pairs_mut().append_pair("signature", &signature);
        send(self.http.request(method, url).header("X-MBX-APIKEY", self.key)).await
    }

    /// Whether the key could move funds off the exchange.
    pub async fn can_withdraw(&self) -> Result<bool, Failure> {
        let limits = self.call(Method::GET, "/sapi/v1/account/apiRestrictions", &[]).await?;
        Ok(limits["enableWithdrawals"] != false || limits["enableInternalTransfer"] == true || limits["permitsUniversalTransfer"] == true)
    }

    pub async fn balances(&self) -> Result<Vec<Balance>> {
        let account = self.call(Method::GET, "/api/v3/account", &[("omitZeroBalances", "true".into())]).await?;
        let balance = |b: &Value| {
            Some(Balance { asset: b["asset"].as_str()?.into(), free: decimal(&b["free"])?, held: decimal(&b["locked"])? })
        };
        account["balances"].as_array().context("no balances")?.iter().map(|b| balance(b).context("a bad balance")).collect()
    }

    pub async fn open_orders(&self, products: &[Product]) -> Result<Vec<Order>> {
        let orders = self.call(Method::GET, "/api/v3/openOrders", &[]).await?;
        orders.as_array().context("orders are not a list")?.iter().map(|o| order(o, products)).collect()
    }

    pub async fn place(&self, new: &NewOrder, product: &Product) -> Result<Order, Failure> {
        let params = [
            ("symbol", code(&product.symbol)),
            ("side", new.side.name().to_uppercase()),
            ("type", "LIMIT".into()),
            ("timeInForce", if new.now_or_never { "IOC" } else { "GTC" }.into()),
            ("quantity", new.size.to_string()),
            ("price", new.price.to_string()),
            ("newClientOrderId", new.client_id.clone()),
            ("newOrderRespType", "FULL".into()),
        ];
        let reply = self.call(Method::POST, "/api/v3/order", &params).await?;
        order(&reply, std::slice::from_ref(product)).map_err(|error| Failure::Unknown(format!("{error:#}")))
    }

    /// Our IDs are `BTC-USDT/123`, because the exchange wants the market too.
    pub async fn cancel(&self, id: &str) -> Result<()> {
        let (symbol, id) = id.split_once('/').context("a Binance order ID looks like BTC-USDT/123")?;
        self.call(Method::DELETE, "/api/v3/order", &[("symbol", code(symbol)), ("orderId", id.into())]).await?;
        Ok(())
    }
}

fn sign(secret: &str, query: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    hmac::sign(&key, query.as_bytes()).as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn order(value: &Value, products: &[Product]) -> Result<Order> {
    let theirs = value["symbol"].as_str().context("an order names no market")?;
    let symbol = products.iter().find(|p| code(&p.symbol) == theirs).map_or(theirs, |p| p.symbol.as_str());
    let field = |name: &str| decimal(&value[name]).with_context(|| format!("an order has no {name}"));
    let (filled, spent) = (field("executedQty")?, field("cummulativeQuoteQty")?);
    Ok(Order {
        id: format!("{symbol}/{}", value["orderId"].as_u64().context("an order has no ID")?),
        market: format!("binance:{symbol}"),
        side: if value["side"] == "BUY" { Side::Buy } else { Side::Sell },
        price: field("price")?,
        size: field("origQty")?,
        filled,
        average: (filled > Decimal::ZERO).then(|| (spent / filled).round_dp(8).normalize()),
        status: match value["status"].as_str() {
            Some("NEW" | "PENDING_NEW" | "PARTIALLY_FILLED") => OrderStatus::Open,
            Some("FILLED") => OrderStatus::Filled,
            Some("REJECTED") => OrderStatus::Rejected,
            _ => OrderStatus::Cancelled,
        },
        reduce_only: false,
        t: value["transactTime"].as_u64().or(value["time"].as_u64()).unwrap_or_else(now_ms),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_like_the_example_in_rfc_4231() {
        assert_eq!(
            sign("Jefe", "what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn a_maker_buyer_means_a_sale() {
        let text = r#"{"e":"aggTrade","s":"BTCUSDT","a":7,"p":"100.50000000","q":"2.0","T":5,"m":true}"#;
        let events = events(&serde_json::from_str(text).unwrap()).unwrap();
        let [Event::Trades { trades, .. }] = &events[..] else { panic!("{events:?}") };
        assert_eq!((trades[0].buy, trades[0].price.to_string()), (false, "100.5".into()));
    }
}
