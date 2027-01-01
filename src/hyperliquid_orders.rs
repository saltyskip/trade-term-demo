//! Orders on Hyperliquid, signed by its own SDK. Only API wallets are accepted:
//! they can trade for an account but not move its funds.
use crate::cex::{Failure, Product, decimal, figure_step, now_ms, send};
use crate::trading::{Balance, NewOrder, Order, OrderStatus, Position, Secret, Side};
use alloy::signers::local::PrivateKeySigner;
use anyhow::{Context, Result, bail, ensure};
use hyperliquid_rust_sdk::{
    BaseUrl, ClientCancelRequest, ClientLimit, ClientOrder, ClientOrderRequest, Error, ExchangeClient, ExchangeDataStatus,
    ExchangeResponseStatus,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;

pub const LIVE: &str = "https://api.hyperliquid.xyz";
pub const TEST: &str = "https://api.hyperliquid-testnet.xyz";
const MIN_VALUE: Decimal = Decimal::TEN;

async fn info(http: &reqwest::Client, base: &str, request: Value) -> Result<Value, Failure> {
    send(http.post(format!("{base}/info")).header("content-type", "application/json").body(request.to_string())).await
}

/// The market called `name`, whatever its capitals. The price step depends on
/// the price, so it is left for `price_step`.
pub async fn product(http: &reqwest::Client, name: &str) -> Result<Option<Product>> {
    let meta = info(http, LIVE, json!({ "type": "meta" })).await.context("asking for the market list")?;
    let markets = meta["universe"].as_array().context("the market list is missing")?;
    let called = |same: &dyn Fn(&str) -> bool| markets.iter().find(|m| m["name"].as_str().is_some_and(same));
    let Some(market) = called(&|n| n == name).or_else(|| called(&|n| n.eq_ignore_ascii_case(name))) else { return Ok(None) };
    let symbol = market["name"].as_str().unwrap_or_default().to_string();
    let decimals = market["szDecimals"].as_u64().filter(|n| *n <= 6).context("a market has no size step")?;
    let size_step = Decimal::new(1, decimals as u32);
    Ok(Some(Product {
        base: symbol.clone(),
        symbol,
        quote: "USD".into(),
        price_step: Decimal::ONE,
        size_step,
        min_size: size_step,
        min_value: MIN_VALUE,
        tradable: market["isDelisted"] != true,
    }))
}

/// Prices have at most five significant figures, though whole numbers are
/// always fine, and at most six decimals less those the size has.
pub fn price_step(price: Decimal, size_step: Decimal) -> Decimal {
    figure_step(price).min(Decimal::ONE).max(Decimal::new(1, 6 - size_step.scale().min(6)))
}

fn signer(secret: &Secret) -> Result<PrivateKeySigner> {
    // The parser's own error could quote the key.
    secret.expose().parse().ok().context("the private key is not valid: it should be 64 hex digits, with or without 0x")
}

/// The account an API wallet trades for.
pub async fn owner(http: &reqwest::Client, base: &str, secret: &Secret) -> Result<String> {
    let address = signer(secret)?.address().to_string().to_lowercase();
    let reply = info(http, base, json!({ "type": "userRole", "user": address })).await?;
    match reply["role"].as_str() {
        Some("agent") => Ok(reply["data"]["user"].as_str().context("the API wallet has no owner")?.into()),
        Some("missing") => bail!("Hyperliquid doesn't know the wallet {address}; create an API wallet at app.hyperliquid.xyz/API"),
        _ => bail!("{address} is a main wallet, whose key can move your funds; create an API wallet at app.hyperliquid.xyz/API"),
    }
}

/// Requests for one account.
pub struct Client<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
    /// The account's own address, not the API wallet's.
    pub user: &'a str,
    pub secret: &'a Secret,
}

impl Client<'_> {
    async fn ask(&self, kind: &str) -> Result<Value> {
        info(self.http, self.base, json!({ "type": kind, "user": self.user })).await.with_context(|| format!("asking for {kind}"))
    }

    pub async fn balances(&self) -> Result<Vec<Balance>> {
        let (perps, spot) = tokio::try_join!(self.ask("clearinghouseState"), self.ask("spotClearinghouseState"))?;
        let value = decimal(&perps["marginSummary"]["accountValue"]).context("the account has no value")?;
        let free = decimal(&perps["withdrawable"]).context("the account has no withdrawable balance")?;
        let mut balances = vec![Balance { asset: "USDC in perps".into(), free, held: (value - free).max(Decimal::ZERO) }];
        for b in spot["balances"].as_array().into_iter().flatten() {
            let (total, held) = (decimal(&b["total"]).context("a bad balance")?, decimal(&b["hold"]).unwrap_or_default());
            let asset = b["coin"].as_str().context("a balance has no name")?.into();
            balances.push(Balance { asset, free: total - held, held });
        }
        balances.retain(|b| !(b.free + b.held).is_zero());
        Ok(balances)
    }

    pub async fn positions(&self) -> Result<Vec<Position>> {
        let state = self.ask("clearinghouseState").await?;
        let position = |p: &Value| {
            Some(Position {
                market: p["coin"].as_str()?.into(),
                size: decimal(&p["szi"])?,
                entry: decimal(&p["entryPx"])?,
                pnl: decimal(&p["unrealizedPnl"]),
                liquidation: decimal(&p["liquidationPx"]),
            })
        };
        let list = state["assetPositions"].as_array().context("no positions")?;
        list.iter().map(|p| position(&p["position"]).context("a bad position")).collect()
    }

    pub async fn open_orders(&self) -> Result<Vec<Order>> {
        let orders = self.ask("frontendOpenOrders").await?;
        let order = |o: &Value| {
            let (size, left) = (decimal(&o["origSz"])?, decimal(&o["sz"])?);
            let market = o["coin"].as_str()?;
            Some(Order {
                id: format!("{market}/{}", o["oid"].as_u64()?),
                market: market.into(),
                side: if o["side"] == "B" { Side::Buy } else { Side::Sell },
                price: decimal(&o["limitPx"])?,
                size,
                filled: size - left,
                average: None,
                status: OrderStatus::Open,
                reduce_only: o["reduceOnly"] == true,
                t: o["timestamp"].as_u64()?,
            })
        };
        orders.as_array().context("orders are not a list")?.iter().map(|o| order(o).context("a bad order")).collect()
    }

    async fn sdk(&self) -> Result<ExchangeClient> {
        let url = match self.base {
            LIVE => BaseUrl::Mainnet,
            TEST => BaseUrl::Testnet,
            _ => BaseUrl::Localhost,
        };
        // It downloads the market list first, with no time limit of its own.
        let client = ExchangeClient::new(Some(self.http.clone()), signer(self.secret)?, Some(url), None, None);
        Ok(timeout(Duration::from_secs(15), client).await.context("Hyperliquid did not answer in time")??)
    }

    pub async fn place(&self, new: &NewOrder, product: &Product) -> Result<Order, Failure> {
        let rejected = |error: anyhow::Error| Failure::Rejected(format!("{error:#}"));
        let request = ClientOrderRequest {
            asset: product.symbol.clone(),
            is_buy: new.side == Side::Buy,
            reduce_only: new.reduce_only,
            limit_px: exact(new.price).map_err(rejected)?,
            sz: exact(new.size).map_err(rejected)?,
            cloid: new.client_id.strip_prefix("ot").and_then(|id| uuid::Uuid::parse_str(id).ok()),
            order_type: ClientOrder::Limit(ClientLimit { tif: if new.now_or_never { "Ioc" } else { "Gtc" }.into() }),
        };
        let client = self.sdk().await.map_err(rejected)?;
        let reply = client.order(request, None).await.map_err(failure)?;
        let order = |id: u64, filled: Decimal, average, status| Order {
            id: format!("{}/{id}", product.symbol),
            market: product.symbol.clone(),
            side: new.side,
            price: new.price,
            size: new.size,
            filled,
            average,
            status,
            reduce_only: new.reduce_only,
            t: now_ms(),
        };
        match only_status(reply)? {
            ExchangeDataStatus::Resting(resting) => Ok(order(resting.oid, Decimal::ZERO, None, OrderStatus::Open)),
            ExchangeDataStatus::Filled(fill) => {
                let number = |text: &str| decimal(&json!(text)).ok_or_else(|| Failure::Unknown("the fill can't be read".into()));
                let (filled, average) = (number(&fill.total_sz)?, number(&fill.avg_px)?);
                let status = match (filled >= new.size, new.now_or_never) {
                    (true, _) => OrderStatus::Filled,
                    (false, true) => OrderStatus::Cancelled,
                    (false, false) => OrderStatus::Open,
                };
                Ok(order(fill.oid, filled, Some(average), status))
            }
            ExchangeDataStatus::Error(why) => Err(Failure::Rejected(why)),
            other => Err(Failure::Unknown(format!("an unexpected answer: {other:?}"))),
        }
    }

    /// Our IDs are `BTC/123`, because the exchange wants the market too.
    pub async fn cancel(&self, id: &str) -> Result<()> {
        let (asset, oid) = id.split_once('/').context("a Hyperliquid order ID looks like BTC/123")?;
        let request = ClientCancelRequest { asset: asset.into(), oid: oid.parse().context("a Hyperliquid order ID looks like BTC/123")? };
        let reply = self.sdk().await?.cancel(request, None).await.map_err(failure)?;
        match only_status(reply)? {
            ExchangeDataStatus::Success => Ok(()),
            ExchangeDataStatus::Error(why) => bail!(why),
            other => bail!("an unexpected answer: {other:?}"),
        }
    }
}

/// The SDK takes floats and writes them with eight decimals. Refuses a number
/// that would come out as a different one.
fn exact(number: Decimal) -> Result<f64> {
    let float = number.to_f64().context("a number is too large")?;
    ensure!(format!("{float:.8}").parse() == Ok(number), "{number} can't be sent exactly");
    Ok(float)
}

fn failure(error: Error) -> Failure {
    match error {
        Error::ClientRequest { error_message, status_code, .. } => Failure::Rejected(format!("{error_message} ({status_code})")),
        // These come before anything is sent.
        Error::AssetNotFound | Error::SignatureFailure(_) | Error::RmpParse(_) | Error::Wallet(_) => Failure::Rejected(error.to_string()),
        _ => Failure::Unknown(error.to_string()),
    }
}

fn only_status(reply: ExchangeResponseStatus) -> Result<ExchangeDataStatus, Failure> {
    match reply {
        ExchangeResponseStatus::Err(why) => Err(Failure::Rejected(why)),
        ExchangeResponseStatus::Ok(reply) => {
            let status = reply.data.and_then(|data| data.statuses.into_iter().next());
            status.ok_or_else(|| Failure::Unknown("the answer says nothing about the order".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn prices_follow_the_venue_rules() {
        for (price, size_step, step) in [
            ("49861.5", "0.00001", "1"),
            ("123456", "0.00001", "1"),
            ("1585.23", "0.0001", "0.1"),
            ("0.012345", "1", "0.000001"),
            ("0.5", "0.1", "0.00001"),
        ] {
            assert_eq!(price_step(d(price), d(size_step)), d(step), "{price}");
        }
        assert!(exact(d("0.00001234")).is_ok() && exact(d("0.000000001")).is_err());
    }

    /// Stands in for the venue: answers each order with the next of `answers`.
    async fn venue(listener: TcpListener, mut answers: Vec<&'static str>) -> Vec<Value> {
        let mut seen = vec![];
        while !answers.is_empty() {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut data = vec![];
            let (head, body) = loop {
                let mut part = [0; 4096];
                let n = stream.read(&mut part).await.unwrap();
                data.extend_from_slice(&part[..n]);
                let text = String::from_utf8(data.clone()).unwrap();
                let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                let length = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length: ").map(|n| n.parse::<usize>().unwrap()));
                if body.len() >= length.unwrap_or(0) {
                    break (head.to_string(), body.to_string());
                }
            };
            let body: Value = serde_json::from_str(&body).unwrap();
            let answer = match body["type"].as_str() {
                Some("meta") => r#"{"universe":[{"name":"BTC","szDecimals":5,"maxLeverage":40}]}"#,
                Some("spotMeta") => r#"{"universe":[],"tokens":[]}"#,
                _ => {
                    assert!(head.starts_with("POST /exchange"));
                    seen.push(body);
                    answers.remove(0)
                }
            };
            let reply = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}", answer.len());
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
        seen
    }

    #[tokio::test]
    async fn orders_go_through_the_sdk_and_back() {
        // The SDK's fixed address for local servers.
        let listener = TcpListener::bind("localhost:3001").await.unwrap();
        let answers = vec![
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.001","avgPx":"49850.5","oid":7}}]}}}"#,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":8}}]}}}"#,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Insufficient margin to place order."}]}}}"#,
            r#"{"status":"err","response":"User or API Wallet does not exist."}"#,
            r#"garbage"#,
            r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
        ];
        let server = tokio::spawn(venue(listener, answers));
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let http = crate::cex::http_client().unwrap();
        let secret = Secret::new(format!("0x{}", "11".repeat(32)));
        let client = Client { http: &http, base: "http://localhost:3001", user: "0x0", secret: &secret };
        let product = Product {
            symbol: "BTC".into(),
            base: "BTC".into(),
            quote: "USD".into(),
            price_step: d("1"),
            size_step: d("0.00001"),
            min_size: d("0.00001"),
            min_value: d("10"),
            tradable: true,
        };
        let new = |now_or_never| NewOrder {
            client_id: "ot00112233445566778899aabbccddeeff".into(),
            side: Side::Buy,
            size: d("0.002"),
            price: d("50300"),
            now_or_never,
            reduce_only: false,
        };
        let partial = client.place(&new(true), &product).await.unwrap();
        assert_eq!((partial.status, partial.filled, partial.average), (OrderStatus::Cancelled, d("0.001"), Some(d("49850.5"))));
        let resting = client.place(&new(false), &product).await.unwrap();
        assert_eq!((resting.status, resting.id.as_str()), (OrderStatus::Open, "BTC/8"));
        assert!(matches!(client.place(&new(true), &product).await, Err(Failure::Rejected(why)) if why.contains("margin")));
        assert!(matches!(client.place(&new(true), &product).await, Err(Failure::Rejected(_))));
        // It may have been accepted, so this must not read as a refusal.
        assert!(matches!(client.place(&new(true), &product).await, Err(Failure::Unknown(_))));
        client.cancel("BTC/8").await.unwrap();

        let seen = server.await.unwrap();
        let sent = &seen[0]["action"]["orders"][0];
        assert_eq!((sent["p"].as_str(), sent["s"].as_str(), sent["b"].as_bool()), (Some("50300"), Some("0.002"), Some(true)));
        assert_eq!(sent["t"]["limit"]["tif"], "Ioc");
        assert_eq!(sent["c"], "0x00112233445566778899aabbccddeeff");
        assert_eq!(seen[1]["action"]["orders"][0]["t"]["limit"]["tif"], "Gtc");
        assert_eq!(seen[5]["action"]["cancels"][0]["o"], 8);
    }
}
