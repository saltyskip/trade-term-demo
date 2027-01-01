//! Headlines from public RSS feeds that need no key: crypto publishers' own,
//! Yahoo Finance by ticker, and a Google News search for markets without one. They run minutes behind, or more. Each market is
//! polled once however many clients want it, and only while one does.
use crate::model::{Article, News};
use crate::venues::base_asset;
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tokio::task::AbortHandle;

const POLL_EVERY: Duration = Duration::from_secs(180);
const KEPT: usize = 40;
const MAX_AGE_MS: u64 = 3 * 86_400_000;
const MAX_BYTES: usize = 4 * 1024 * 1024;

/// Ticker, name, and the Yahoo symbol where it is unambiguous.
const NAMES: &[(&str, &str, Option<&str>)] = &[
    ("BTC", "Bitcoin", Some("BTC-USD")),
    ("ETH", "Ethereum", Some("ETH-USD")),
    ("SOL", "Solana", Some("SOL-USD")),
    ("XRP", "XRP", Some("XRP-USD")),
    ("DOGE", "Dogecoin", Some("DOGE-USD")),
    ("HYPE", "Hyperliquid", None),
];

/// These cover every market, so one download serves them all.
const PUBLISHERS: &[(&str, &str)] = &[
    ("Bitcoin Magazine", "https://bitcoinmagazine.com/feed"),
    ("Blockonomi", "https://blockonomi.com/feed/"),
    ("Cointelegraph", "https://cointelegraph.com/rss"),
    ("Crypto News", "https://crypto.news/feed/"),
    ("CryptoSlate", "https://cryptoslate.com/feed/"),
    ("Decrypt", "https://decrypt.co/feed"),
    ("The Block", "https://www.theblock.co/rss.xml"),
    ("Unchained", "https://unchainedcrypto.com/feed/"),
];

/// The publishers' latest stories, and when they were downloaded.
type Published = tokio::sync::Mutex<Option<(Instant, Vec<Article>)>>;

/// Polling stops when the last clone is dropped.
pub struct Topic {
    pub updates: watch::Receiver<News>,
    task: AbortHandle,
}

impl Drop for Topic {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct Headlines {
    client: reqwest::Client,
    topics: Mutex<HashMap<String, Weak<Topic>>>,
    published: Arc<Published>,
}

impl Headlines {
    pub fn new() -> Result<Self> {
        Ok(Self { client: client()?, topics: Mutex::default(), published: Arc::default() })
    }

    pub fn subscribe(&self, market: &str) -> Arc<Topic> {
        let mut topics = self.topics.lock().unwrap();
        topics.retain(|_, topic| topic.strong_count() > 0);
        if let Some(topic) = topics.get(market).and_then(Weak::upgrade) {
            return topic;
        }
        let (tx, updates) = watch::channel(News { market: market.into(), articles: vec![], problem: None });
        let task = tokio::spawn(poll(self.client.clone(), self.published.clone(), market.into(), tx)).abort_handle();
        let topic = Arc::new(Topic { updates, task });
        topics.insert(market.into(), Arc::downgrade(&topic));
        topic
    }
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .use_rustls_tls()
        .user_agent("Mozilla/5.0 (compatible; rss-reader)")
        .timeout(Duration::from_secs(15))
        .build()?)
}

/// The feed for one market alone.
fn feed(market: &str) -> String {
    let market = base_asset(market);
    let known = NAMES.iter().find(|(ticker, ..)| *ticker == market);
    let search = known.map_or_else(|| format!("{market} crypto when:2d"), |(_, name, _)| format!("{name} when:2d"));
    let url = match known.and_then(|(_, _, symbol)| *symbol) {
        Some(symbol) => reqwest::Url::parse_with_params(
            "https://feeds.finance.yahoo.com/rss/2.0/headline",
            [("s", symbol), ("region", "US"), ("lang", "en-US")],
        ),
        None => reqwest::Url::parse_with_params(
            "https://news.google.com/rss/search",
            [("q", search.as_str()), ("hl", "en-US"), ("gl", "US"), ("ceid", "US:en")],
        ),
    };
    url.expect("a fixed address").into()
}

async fn latest(client: &reqwest::Client, published: &Published) -> Vec<Article> {
    let mut published = published.lock().await;
    if let Some((at, articles)) = &*published
        && at.elapsed() < POLL_EVERY / 2
    {
        return articles.clone();
    }
    let downloads = PUBLISHERS.iter().map(|&(name, url)| async move {
        let mut articles = fetch(client, url).await.unwrap_or_else(|error| {
            // One of eight failing isn't worth a warning in the pane.
            eprintln!("news: {name}: {error:#}");
            vec![]
        });
        articles.iter_mut().for_each(|article| article.source = name.into());
        articles
    });
    let articles = futures_util::future::join_all(downloads).await.concat();
    *published = Some((Instant::now(), articles.clone()));
    articles
}

/// The stories whose headline names a market.
fn about(market: &str, articles: &[Article]) -> Vec<Article> {
    let market = base_asset(market);
    let name = NAMES.iter().find(|(ticker, ..)| *ticker == market).map_or(market, |(_, name, _)| name);
    // Tickers only count in capitals: "hype" is also a word.
    let names_it = |title: &str| {
        title.split(|c: char| !c.is_alphanumeric()).any(|word| {
            word == market || (name != market && word.eq_ignore_ascii_case(name))
        })
    };
    articles.iter().filter(|article| names_it(&article.title)).cloned().collect()
}

async fn poll(client: reqwest::Client, published: Arc<Published>, market: String, tx: watch::Sender<News>) {
    loop {
        let mut found = about(&market, &latest(&client, &published).await);
        let mut problem = None;
        match fetch(&client, &feed(&market)).await {
            Ok(articles) => found.extend(articles),
            Err(error) => {
                eprintln!("news: {market}: {error:#}");
                problem = Some(format!("{error:#}"));
            }
        }
        tx.send_modify(|news| {
            // Keep what we had, so one failed poll doesn't empty the list.
            found.append(&mut news.articles);
            news.articles = tidy(found, now_ms());
            news.problem = problem;
        });
        tokio::time::sleep(POLL_EVERY).await;
    }
}

async fn fetch(client: &reqwest::Client, url: &str) -> Result<Vec<Article>> {
    parse(&get(client, url).await?)
}

async fn get(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut body = vec![];
    while let Some(chunk) = response.chunk().await? {
        ensure!(body.len() + chunk.len() <= MAX_BYTES, "the page is too large");
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn parse(body: &[u8]) -> Result<Vec<Article>> {
    let feed = feed_rs::parser::parse(body).context("reading the feed")?;
    let articles = feed.entries.into_iter().filter_map(|entry| {
        let url = reqwest::Url::parse(&entry.links.first()?.href).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let title = clean(&entry.title?.content);
        let site = url.host_str()?.trim_start_matches("www.").to_string();
        // Google News puts the publisher at the end of the headline.
        let (title, source) = match title.rsplit_once(" - ") {
            Some((title, source)) if site == "news.google.com" => (title.to_string(), source.to_string()),
            _ if site == "finance.yahoo.com" => (title, "Yahoo Finance".to_string()),
            _ => (title, site),
        };
        let t = u64::try_from(entry.published.or(entry.updated)?.timestamp().as_millisecond()).ok()?;
        Some(Article { t, title, source, url: url.into() })
    });
    Ok(articles.collect())
}

/// Headlines come from strangers and end up in a terminal, so nothing that
/// could be a control sequence gets through.
fn clean(text: &str) -> String {
    let printable: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    printable.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Newest first, without repeats of a story or anything old.
fn tidy(mut articles: Vec<Article>, now: u64) -> Vec<Article> {
    articles.sort_by_key(|article| std::cmp::Reverse(article.t));
    let mut seen = HashSet::new();
    articles.retain(|article| {
        let key: String = article.title.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
        article.t + MAX_AGE_MS > now && !key.is_empty() && seen.insert(key)
    });
    articles.truncate(KEPT);
    articles
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_feed_and_drops_what_is_unsafe_or_repeated() {
        let item = |title: &str, link: &str| {
            format!("<item><title>{title}</title><link>{link}</link><pubDate>Wed, 23 Dec 2026 15:00:00 GMT</pubDate></item>")
        };
        let feed = format!(
            "<rss version=\"2.0\"><channel><title>x</title>{}{}{}</channel></rss>",
            item("Bitcoin&#x9b;2J - up 3% - Reuters", "https://news.google.com/a"),
            item("bitcoin 2j up 3%", "https://www.example.com/b"),
            item("Bad link", "file:///etc/passwd"),
        );
        let articles = parse(feed.as_bytes()).unwrap();
        assert_eq!(articles.len(), 2);
        assert_eq!((articles[0].title.as_str(), articles[0].source.as_str()), ("Bitcoin 2J - up 3%", "Reuters"));
        assert_eq!(articles[1].source, "example.com");
        assert_eq!(about("BTC", &articles).len(), 2);
        assert!(about("ETH", &articles).is_empty());
        let t = articles[0].t;
        assert_eq!(tidy(articles.clone(), t).len(), 1);
        assert!(tidy(articles, t + MAX_AGE_MS).is_empty());
    }
}
