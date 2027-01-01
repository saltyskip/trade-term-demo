//! Coinbase Advanced Trade.
use crate::cex::{Event, Failure, Product, Topic, decimal, now_ms, send};
use crate::model::{Candle, Interval, Level, Trade};
use crate::trading::{Balance, NewOrder, Order, OrderStatus, Secret, Side};
use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair};
use base64::prelude::*;
use reqwest::Method;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::time::Duration;

pub const STREAM: &str = "wss://advanced-trade-ws.coinbase.com";
pub const LIVE: &str = "https://api.coinbase.com";
/// Always gives the same canned replies, whatever is asked of it.
pub const TEST: &str = "https://api-sandbox.coinbase.com";
const API: &str = "/api/v3/brokerage";

async fn get(http: &reqwest::Client, path: &str, query: &[(&str, String)]) -> Result<Value> {
    let url = reqwest::Url::parse_with_params(&format!("{LIVE}{API}/market/{path}"), query)?;
    send(http.get(url)).await.with_context(|| format!("asking for {path}"))
}

pub async fn products(http: &reqwest::Client) -> Result<Vec<Product>> {
    let reply = get(http, "products", &[("product_type", "SPOT".into())]).await?;
    Ok(reply["products"].as_array().context("the market list is missing")?.iter().filter_map(product).collect())
}

fn product(value: &Value) -> Option<Product> {
    Some(Product {
        symbol: value["product_id"].as_str()?.into(),
        base: value["base_currency_id"].as_str()?.into(),
        quote: value["quote_currency_id"].as_str()?.into(),
        price_step: decimal(&value["price_increment"])?,
        size_step: decimal(&value["base_increment"])?,
        min_size: decimal(&value["base_min_size"])?,
        min_value: decimal(&value["quote_min_size"])?,
        tradable: value["is_disabled"] != true && value["trading_disabled"] != true && value["status"] == "online",
    })
}

pub fn subscribe(symbol: &str, topic: Topic) -> Vec<Value> {
    let channels: &[&str] = match topic {
        Topic::Book => &["heartbeats", "level2", "ticker"],
        // Its own candle channel only has five-minute candles.
        Topic::Trades | Topic::Candles(_) => &["heartbeats", "market_trades"],
    };
    channels.iter().map(|channel| json!({ "type": "subscribe", "product_ids": [symbol], "channel": channel })).collect()
}

pub fn events(message: &Value) -> Result<Vec<Event>> {
    ensure!(message["type"] != "error", "the venue reported: {message}");
    let mut events = vec![];
    for event in message["events"].as_array().into_iter().flatten() {
        let first = event["type"] == "snapshot";
        match message["channel"].as_str() {
            Some("l2_data") => {
                let mut levels = [vec![], vec![]];
                for update in event["updates"].as_array().into_iter().flatten() {
                    let side = if update["side"] == "bid" { 0 } else { 1 };
                    levels[side].push(Level {
                        price: decimal(&update["price_level"]).context("a level has no price")?,
                        size: decimal(&update["new_quantity"]).context("a level has no size")?,
                    });
                }
                events.push(if first { Event::Snapshot(levels) } else { Event::Diff { ids: None, levels } });
            }
            Some("market_trades") => {
                // They come newest first.
                let trades = event["trades"].as_array().into_iter().flatten().rev().map(trade).collect::<Result<_>>()?;
                events.push(Event::Trades { replay: first, trades });
            }
            Some("ticker") => {
                for ticker in event["tickers"].as_array().into_iter().flatten() {
                    let (price, percent) = (decimal(&ticker["price"]), decimal(&ticker["price_percent_chg_24_h"]));
                    let prev_day = price.zip(percent).and_then(|(price, percent)| {
                        price.checked_div(Decimal::ONE + percent / Decimal::ONE_HUNDRED).map(|p| p.round_dp(price.scale() + 2))
                    });
                    let volume = decimal(&ticker["volume_24_h"]).zip(price).and_then(|(v, p)| v.checked_mul(p));
                    events.push(Event::Stats { prev_day, day_volume_usd: volume.map(|v| v.round_dp(2)) });
                }
            }
            _ => {}
        }
    }
    Ok(events)
}

fn trade(value: &Value) -> Result<Trade> {
    let time = value["time"].as_str().context("a trade has no time")?;
    Ok(Trade {
        id: value["trade_id"].as_str().and_then(|id| id.parse().ok()).context("a trade has no ID")?,
        t: parse_time(time).with_context(|| format!("a trade's time is {time:?}"))?,
        price: decimal(&value["price"]).context("a trade has no price")?,
        size: decimal(&value["size"]).context("a trade has no size")?,
        // Theirs is the maker's side. Checked against live data: sweeps marked
        // SELL walk the price up.
        buy: value["side"] == "SELL",
    })
}

/// `2026-12-25T23:59:35.758435001Z` to Unix milliseconds.
fn parse_time(text: &str) -> Option<u64> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
    let mut date = date.splitn(3, '-').map(|n| n.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let mut time = time.splitn(3, ':');
    let (hour, minute): (i64, i64) = (time.next()?.parse().ok()?, time.next()?.parse().ok()?);
    let seconds: f64 = time.next()?.parse().ok()?;
    // Days since 1970, counting years from March so leap days come last.
    let (y, m) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    u64::try_from(((days * 24 + hour) * 60 + minute) * 60_000 + (seconds * 1000.0) as i64).ok()
}

pub async fn candles(http: &reqwest::Client, symbol: &str, interval: Interval, from: u64, to: u64) -> Result<Vec<Candle>> {
    let size = match interval {
        Interval::M1 => "ONE_MINUTE",
        Interval::M5 => "FIVE_MINUTE",
        Interval::M15 => "FIFTEEN_MINUTE",
        Interval::H1 => "ONE_HOUR",
        Interval::H4 => "FOUR_HOUR",
        Interval::D1 => "ONE_DAY",
    };
    let query = [("start", (from / 1000).to_string()), ("end", (to / 1000).to_string()), ("granularity", size.into())];
    let reply = get(http, &format!("products/{symbol}/candles"), &query).await?;
    let candle = |c: &Value| {
        Some(Candle {
            t: c["start"].as_str()?.parse::<u64>().ok()? * 1000,
            o: decimal(&c["open"])?,
            h: decimal(&c["high"])?,
            l: decimal(&c["low"])?,
            c: decimal(&c["close"])?,
            v: decimal(&c["volume"])?,
        })
    };
    reply["candles"].as_array().context("candles are not a list")?.iter().map(|c| candle(c).context("a bad candle")).collect()
}

/// Signed requests for one account. The sandbox needs no key.
pub struct Client<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
    pub key: Option<(&'a str, &'a Secret)>,
}

impl Client<'_> {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, Failure> {
        let mut request = self.http.request(method.clone(), format!("{}{API}{path}", self.base));
        if let Some((name, secret)) = self.key {
            let host = self.base.split_once("://").map_or(self.base, |(_, host)| host);
            let bare = path.split('?').next().unwrap_or(path);
            let token = token(name, secret.expose(), &format!("{method} {host}{API}{bare}"), now_ms() / 1000)
                .map_err(|error| Failure::Rejected(format!("{error:#}")))?;
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.header("content-type", "application/json").body(body.to_string());
        }
        send(request).await
    }

    /// Whether the key could move funds out of the account.
    pub async fn can_withdraw(&self) -> Result<bool, Failure> {
        Ok(self.call(Method::GET, "/key_permissions", None).await?["can_transfer"] != false)
    }

    pub async fn balances(&self) -> Result<Vec<Balance>> {
        let (mut balances, mut cursor) = (vec![], String::new());
        loop {
            let reply = self.call(Method::GET, &format!("/accounts?limit=250&cursor={cursor}"), None).await?;
            for account in reply["accounts"].as_array().context("no accounts")? {
                balances.push(Balance {
                    asset: account["currency"].as_str().context("an account has no currency")?.into(),
                    free: decimal(&account["available_balance"]["value"]).context("an account has no balance")?,
                    held: decimal(&account["hold"]["value"]).unwrap_or_default(),
                });
            }
            let next = reply["cursor"].as_str().unwrap_or_default();
            if reply["has_next"] != true || next.is_empty() || next == cursor {
                break;
            }
            cursor = next.into();
        }
        balances.retain(|b| !(b.free + b.held).is_zero());
        Ok(balances)
    }

    pub async fn open_orders(&self) -> Result<Vec<Order>> {
        let reply = self.call(Method::GET, "/orders/historical/batch?order_status=OPEN", None).await?;
        let orders = reply["orders"].as_array().context("orders are not a list")?;
        // The sandbox ignores the filter.
        Ok(orders.iter().map(order).collect::<Result<Vec<_>>>()?.into_iter().filter(|o| o.status == OrderStatus::Open).collect())
    }

    pub async fn place(&self, new: &NewOrder, product: &Product) -> Result<Order, Failure> {
        let kind = if new.now_or_never { "sor_limit_ioc" } else { "limit_limit_gtc" };
        let body = json!({
            "client_order_id": new.client_id,
            "product_id": product.symbol,
            "side": new.side.name().to_uppercase(),
            "order_configuration": { kind: { "base_size": new.size.to_string(), "limit_price": new.price.to_string() } },
        });
        let reply = self.call(Method::POST, "/orders", Some(body)).await?;
        if reply["success"] != true {
            let error = &reply["error_response"];
            let why = ["message", "error_details", "preview_failure_reason", "error"]
                .iter()
                .find_map(|name| error[*name].as_str().filter(|text| !text.is_empty()));
            return Err(Failure::Rejected(why.unwrap_or("Coinbase refused the order").into()));
        }
        let Some(id) = reply["success_response"]["order_id"].as_str() else {
            return Err(Failure::Unknown("Coinbase accepted the order but gave no ID".into()));
        };
        // The reply doesn't say what filled, so ask until it settles.
        let mut latest = None;
        for _ in 0..5 {
            if let Ok(found) = self.call(Method::GET, &format!("/orders/historical/{id}"), None).await
                && let Ok(found) = order(&found["order"])
            {
                let settled = found.status != OrderStatus::Open || !new.now_or_never;
                latest = Some(found);
                if settled {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(latest.unwrap_or_else(|| Order {
            id: id.into(),
            market: format!("coinbase:{}", product.symbol),
            side: new.side,
            price: new.price,
            size: new.size,
            filled: Decimal::ZERO,
            average: None,
            status: OrderStatus::Unknown,
            reduce_only: false,
            t: now_ms(),
        }))
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        let reply = self.call(Method::POST, "/orders/batch_cancel", Some(json!({ "order_ids": [id] }))).await?;
        let result = &reply["results"][0];
        if result["success"] != true {
            bail!("Coinbase did not cancel it: {}", result["failure_reason"].as_str().unwrap_or("no reason given"));
        }
        Ok(())
    }
}

/// A JWT that is good for one kind of request for two minutes.
fn token(name: &str, secret: &str, uri: &str, now: u64) -> Result<String> {
    let mut nonce = [0u8; 16];
    aws_lc_rs::rand::fill(&mut nonce).ok().context("no random numbers")?;
    let nonce: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let key = Key::parse(secret)?;
    let algorithm = if matches!(key, Key::Ecdsa(_)) { "ES256" } else { "EdDSA" };
    let header = json!({ "alg": algorithm, "typ": "JWT", "kid": name, "nonce": nonce });
    let claims = json!({ "sub": name, "iss": "cdp", "nbf": now, "exp": now + 120, "uri": uri });
    let encode = |value: &Value| BASE64_URL_SAFE_NO_PAD.encode(value.to_string());
    let message = format!("{}.{}", encode(&header), encode(&claims));
    let signature = match &key {
        Key::Ecdsa(pair) => {
            let signature = pair.sign(&SystemRandom::new(), message.as_bytes()).ok().context("signing failed")?;
            BASE64_URL_SAFE_NO_PAD.encode(signature)
        }
        Key::Ed25519(pair) => BASE64_URL_SAFE_NO_PAD.encode(pair.sign(message.as_bytes())),
    };
    Ok(format!("{message}.{signature}"))
}

enum Key {
    Ecdsa(EcdsaKeyPair),
    Ed25519(Ed25519KeyPair),
}

impl Key {
    /// Coinbase gives out ECDSA keys as PEM and Ed25519 keys as bare base64.
    fn parse(secret: &str) -> Result<Self> {
        let is_pem = secret.contains("-----BEGIN");
        // Pasted PEM often has its line breaks written out as \n.
        let text = secret.replace("\\n", "\n");
        let body: String = text.lines().filter(|line| !line.starts_with("-----")).map(str::trim).collect();
        let bytes = BASE64_STANDARD.decode(body).ok().context("the private key is not valid base64 or PEM")?;
        if is_pem {
            let pair = EcdsaKeyPair::from_private_key_der(&ECDSA_P256_SHA256_FIXED_SIGNING, &bytes);
            return Ok(Self::Ecdsa(pair.ok().context("the private key is not a P-256 key")?));
        }
        ensure!(bytes.len() == 64, "the private key is not an Ed25519 key");
        let pair = Ed25519KeyPair::from_seed_and_public_key(&bytes[..32], &bytes[32..]);
        Ok(Self::Ed25519(pair.ok().context("the private key is not an Ed25519 key")?))
    }
}

pub fn check_key(secret: &str) -> Result<()> {
    Key::parse(secret).map(drop)
}

fn order(value: &Value) -> Result<Order> {
    let symbol = value["product_id"].as_str().context("an order names no market")?;
    // One entry, named after the kind of order.
    let settings = value["order_configuration"].as_object().and_then(|kinds| kinds.values().next()).unwrap_or(&Value::Null);
    let filled = decimal(&value["filled_size"]).unwrap_or_default();
    let average = decimal(&value["average_filled_price"]).filter(|price| !price.is_zero());
    Ok(Order {
        id: value["order_id"].as_str().context("an order has no ID")?.into(),
        market: format!("coinbase:{symbol}"),
        side: if value["side"] == "BUY" { Side::Buy } else { Side::Sell },
        price: decimal(&settings["limit_price"]).or(average).unwrap_or_default(),
        size: decimal(&settings["base_size"]).unwrap_or(filled),
        filled,
        average,
        status: match value["status"].as_str() {
            Some("PENDING" | "OPEN" | "QUEUED" | "CANCEL_QUEUED" | "EDIT_QUEUED") => OrderStatus::Open,
            Some("FILLED") => OrderStatus::Filled,
            Some("CANCELLED" | "EXPIRED") => OrderStatus::Cancelled,
            Some("FAILED") => OrderStatus::Rejected,
            _ => OrderStatus::Unknown,
        },
        reduce_only: false,
        t: value["created_time"].as_str().and_then(parse_time).unwrap_or_else(now_ms),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::encoding::AsDer;
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, ED25519, KeyPair, UnparsedPublicKey};

    #[test]
    fn times_become_unix_milliseconds() {
        assert_eq!(parse_time("2026-12-25T23:59:35.758435001Z"), Some(1_798_243_175_758));
        assert_eq!(parse_time("2024-02-29T00:00:00Z"), Some(1_709_164_800_000));
        assert_eq!(parse_time("yesterday"), None);
    }

    #[test]
    fn tokens_verify_with_either_kind_of_key() {
        let ecdsa = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
        let der: aws_lc_rs::encoding::EcPrivateKeyRfc5915Der = ecdsa.private_key().as_der().unwrap();
        let pem = format!("-----BEGIN EC PRIVATE KEY-----\\n{}\\n-----END EC PRIVATE KEY-----\\n", BASE64_STANDARD.encode(der.as_ref()));
        let seed = [7u8; 32];
        let ed = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let bare = BASE64_STANDARD.encode([&seed[..], ed.public_key().as_ref()].concat());

        for (secret, algorithm) in [(&pem, "ES256"), (&bare, "EdDSA")] {
            let token = token("organizations/a/apiKeys/b", secret, "GET api.coinbase.com/x", 1000).unwrap();
            let (message, signature) = token.rsplit_once('.').unwrap();
            let signature = BASE64_URL_SAFE_NO_PAD.decode(signature).unwrap();
            if algorithm == "ES256" {
                UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, ecdsa.public_key().as_ref()).verify(message.as_bytes(), &signature).unwrap();
            } else {
                UnparsedPublicKey::new(&ED25519, ed.public_key().as_ref()).verify(message.as_bytes(), &signature).unwrap();
            }
            let part = |n: usize| -> Value {
                serde_json::from_slice(&BASE64_URL_SAFE_NO_PAD.decode(message.split('.').nth(n).unwrap()).unwrap()).unwrap()
            };
            assert_eq!(part(0)["alg"], algorithm);
            assert_eq!((part(1)["exp"].as_u64(), part(1)["uri"].as_str()), (Some(1120), Some("GET api.coinbase.com/x")));
        }
        assert!(check_key("not a key").is_err());
    }

    #[test]
    fn a_maker_sale_means_a_buy_and_trades_are_oldest_first() {
        let text = r#"{"channel":"market_trades","events":[{"type":"update","trades":[
            {"trade_id":"2","price":"101","size":"1","time":"2026-12-25T00:00:01Z","side":"SELL"},
            {"trade_id":"1","price":"100","size":"1","time":"2026-12-25T00:00:00Z","side":"BUY"}]}]}"#;
        let events = events(&serde_json::from_str(text).unwrap()).unwrap();
        let [Event::Trades { replay: false, trades }] = &events[..] else { panic!("{events:?}") };
        assert_eq!(trades.iter().map(|t| (t.id, t.buy)).collect::<Vec<_>>(), [(1, false), (2, true)]);
    }
}
