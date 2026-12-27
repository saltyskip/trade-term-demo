//! The parts that are text: the stats line, the order book and the trades.
use crate::chart::number;
use serde_json::Value;
use std::fmt::Write;

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[38;2;125;133;144m";
const WARN: &str = "\x1b[38;2;227;179;65m";
const UP: &str = "\x1b[38;2;38;166;154m";
const DOWN: &str = "\x1b[38;2;239;83;80m";
const UP_ROW: &str = "\x1b[38;2;213;236;233;48;2;20;63;59m";
const DOWN_ROW: &str = "\x1b[38;2;243;217;216;48;2;79;36;35m";
const UP_LARGE: &str = "\x1b[1;38;2;255;255;255;48;2;28;109;101m";
const DOWN_LARGE: &str = "\x1b[1;38;2;255;255;255;48;2;143;52;50m";

pub struct Trade {
    pub t: i64,
    pub price: f64,
    pub size: f64,
    pub buy: bool,
}

pub fn parse(value: &Value) -> Option<f64> {
    value.as_str()?.parse().ok()
}

pub fn compact(n: f64) -> String {
    let (n, unit) = match n {
        n if n >= 1e9 => (n / 1e9, "B"),
        n if n >= 1e6 => (n / 1e6, "M"),
        n if n >= 1e3 => (n / 1e3, "K"),
        n => (n, ""),
    };
    let decimals = match n {
        n if n >= 100.0 => 0,
        n if n >= 10.0 => 1,
        n if n >= 0.1 || n == 0.0 => 2,
        _ => 4,
    };
    format!("{n:.decimals$}{unit}")
}

/// Text placed at a cell, starting from column and row 1.
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl Area {
    /// One full row: pieces of (style, text), cut or padded to the width.
    fn row(&self, out: &mut String, y: usize, pieces: &[(&str, &str)]) {
        if y >= self.height {
            return;
        }
        let _ = write!(out, "\x1b[{};{}H{RESET}", self.y + y, self.x);
        let mut left = self.width;
        for (style, text) in pieces {
            let text: String = text.chars().filter(|c| !c.is_control()).take(left).collect();
            left -= text.chars().count();
            let _ = write!(out, "{style}{text}{RESET}");
        }
        let _ = write!(out, "{:left$}", "");
    }

    fn blank(&self, out: &mut String, from: usize) {
        for y in from..self.height {
            self.row(out, y, &[]);
        }
    }
}

pub fn stats(out: &mut String, area: &Area, data: &Value, range: Option<(f64, f64)>, decimals: usize, now_ms: i64) {
    let get = |key: &str| parse(&data["stats"][key]);
    let Some(mid) = parse(&data["mid"]) else { return area.row(out, 0, &[(DIM, "connecting…")]) };
    let old = data["received_ms"].as_i64().is_none_or(|at| now_ms - at > 10_000);
    let (style, status) = match data["status"].as_str() {
        Some("live") if old => (WARN, "▲ stale"),
        Some("live") => (UP, "● live"),
        Some("stale") => (WARN, "▲ stale"),
        Some("connecting") => (WARN, "○ connecting"),
        _ => (DOWN, "✕ disconnected"),
    };
    let change = get("prev_day").filter(|p| *p != 0.0).map_or(0.0, |p| (mid / p - 1.0) * 100.0);
    let day = format!("{change:+.2}% ");
    let price = format!(" {}  ", number(mid, decimals.max(1)));
    let mut pieces = vec![
        (if style == UP { "\x1b[1m" } else { DIM }, price),
        (if change >= 0.0 { UP } else { DOWN }, day),
        (style, format!(" {status}")),
    ];
    if let Some((high, low)) = range {
        pieces.extend([(DIM, "   24h ".into()), ("", format!("{}–{}", number(low, decimals), number(high, decimals)))]);
    }
    if let Some(volume) = get("day_volume_usd") {
        pieces.extend([(DIM, "   vol ".into()), ("", format!("${}", compact(volume)))]);
    }
    if let Some(interest) = get("open_interest") {
        pieces.extend([(DIM, "   OI ".into()), ("", format!("${}", compact(interest * mid)))]);
    }
    if let (Some(funding), Some(next)) = (get("funding"), data["stats"]["next_funding_ms"].as_i64()) {
        let left = ((next - now_ms) / 1000).max(0);
        pieces.extend([
            (DIM, "   funding ".into()),
            (if funding >= 0.0 { UP } else { DOWN }, format!("{:.4}%", funding * 100.0)),
            (DIM, format!(" in {}:{:02}", left / 60, left % 60)),
        ]);
    }
    let pieces: Vec<(&str, &str)> = pieces.iter().map(|(style, text)| (*style, text.as_str())).collect();
    area.row(out, 0, &pieces);
}

struct Level {
    price: f64,
    size: f64,
    total: f64,
}

pub fn ladder(out: &mut String, area: &Area, data: &Value, book: &Value, grouping: u64) {
    let side = |key: &str, rows: usize| -> Vec<Level> {
        let mut total = 0.0;
        let levels = book[key].as_array().into_iter().flatten().take(rows).filter_map(|level| {
            let (price, size) = (parse(&level["price"])?, parse(&level["size"])?);
            total += size;
            Some(Level { price, size, total })
        });
        levels.collect()
    };
    let rows = (area.height.saturating_sub(3)) / 2;
    let rows = rows.min(side("asks", rows).len()).min(side("bids", rows).len());
    let (asks, bids) = (side("asks", rows), side("bids", rows));
    if rows == 0 {
        area.row(out, 0, &[(DIM, "loading book…")]);
        return area.blank(out, 1);
    }
    let texts = book["asks"].as_array().into_iter().chain(book["bids"].as_array()).flat_map(|side| side.iter().take(rows));
    let places = texts.filter_map(|l| Some(l["price"].as_str()?.split_once('.')?.1.trim_end_matches('0').len())).max().unwrap_or(0);
    let mut sizes: Vec<f64> = asks.iter().chain(&bids).map(|l| l.size).collect();
    sizes.sort_by(f64::total_cmp);
    let large = (sizes[sizes.len().div_ceil(2) - 1] * 4.0).max(sizes[sizes.len() - 1] * 0.4);
    let (ask_total, bid_total) = (asks[rows - 1].total, bids[rows - 1].total);
    let most = ask_total.max(bid_total).max(1e-12);

    let wide = 10;
    let each = (area.width - wide - 1) / 2;
    let rest = area.width - wide - each - 1;
    let step = if grouping > 1 { format!("price ×{grouping}") } else { "price".into() };
    area.row(out, 0, &[(DIM, &format!("{step:<wide$}{:>each$}{:>rest$}", "size", "total"))]);
    let mut line = |y: usize, level: &Level, styles: [&str; 3]| {
        let text = format!("{:<wide$}{:>each$}{:>rest$} ", number(level.price, places), compact(level.size), compact(level.total));
        // The bar grows from the right, under the totals.
        let filled = ((level.total / most * area.width as f64).round() as usize).clamp(1, area.width);
        let cut = area.width - filled;
        let (head, tail): (String, String) = (text.chars().take(cut).collect(), text.chars().skip(cut).collect());
        area.row(out, y, &[(styles[0], &head), (if level.size >= large { styles[2] } else { styles[1] }, &tail)]);
    };
    for i in 0..rows {
        line(rows - i, &asks[i], [DOWN, DOWN_ROW, DOWN_LARGE]);
        line(rows + 2 + i, &bids[i], [UP, UP_ROW, UP_LARGE]);
    }
    let best = |key: &str| parse(&data[key][0]["price"]).unwrap_or(0.0);
    let (ask, bid) = (best("asks"), best("bids"));
    let middle = (ask + bid) / 2.0;
    let spread = format!("  {:.2} bps wide", (ask - bid) / middle.max(1e-12) * 1e4);
    area.row(out, rows + 1, &[("\x1b[1m", &number(middle, places.max(1))), (DIM, &spread)]);
    let share = bid_total / (bid_total + ask_total).max(1e-12);
    let bar = area.width - 11;
    let filled = (share * bar as f64).round() as usize;
    area.row(out, rows * 2 + 2, &[
        (UP, &format!("{:3.0}% {}", share * 100.0, "━".repeat(filled))),
        (DOWN, &format!("{} {:3.0}%", "━".repeat(bar - filled), (1.0 - share) * 100.0)),
    ]);
    area.blank(out, rows * 2 + 3);
}

/// Newest first. Fills of one order show as one row.
pub fn tape(out: &mut String, area: &Area, trades: &[Trade], decimals: usize) {
    let mut orders: Vec<Trade> = vec![];
    let (mut bought, mut sold) = (0.0, 0.0);
    for trade in trades {
        *(if trade.buy { &mut bought } else { &mut sold }) += trade.size * trade.price;
        match orders.last_mut() {
            Some(order) if order.t == trade.t && order.buy == trade.buy => {
                order.size += trade.size;
                order.price = trade.price;
            }
            _ => orders.push(Trade { ..*trade }),
        }
    }
    if orders.is_empty() {
        area.row(out, 0, &[(DIM, "waiting for trades…")]);
        return area.blank(out, 1);
    }
    let mut values: Vec<f64> = orders.iter().map(|o| o.size * o.price).collect();
    values.sort_by(f64::total_cmp);
    let large = values[((values.len() as f64 * 0.95).ceil() as usize - 1).min(values.len() - 1)].max(1.0);
    let share = bought / (bought + sold).max(1e-12) * 100.0;
    let buying = format!("{share:.0}% buying");
    let gap = " ".repeat(area.width.saturating_sub(6 + buying.len()));
    area.row(out, 0, &[(DIM, "trades"), ("", &gap), (if share >= 50.0 { UP } else { DOWN }, &buying)]);
    for (y, order) in (1..area.height).zip(orders.iter().rev()) {
        let tm = crate::chart::local(order.t);
        let time = format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
        let value = order.size * order.price;
        let each = (area.width - 20) / 2;
        let rest = area.width - 20 - each;
        let text = format!(" {:<10}{:>each$}{:>rest$} ", number(order.price, decimals), compact(order.size), format!("${}", compact(value)));
        let style = match (order.buy, value >= large) {
            (true, true) => UP_LARGE,
            (false, true) => DOWN_LARGE,
            (true, false) => UP,
            (false, false) => DOWN,
        };
        area.row(out, y, &[(DIM, &time), (style, &text)]);
    }
    area.blank(out, orders.len() + 1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What a terminal would show, without the styles.
    fn plain(text: &str) -> Vec<String> {
        text.split("\x1b[").filter(|part| !part.is_empty()).map(|part| part.split_once(['m', 'H']).unwrap()).fold(vec![], |mut rows, (codes, text)| {
            if codes.contains(';') && codes.split(';').count() == 2 && !codes.starts_with('1') || rows.is_empty() {
                rows.push(String::new());
            }
            rows.last_mut().unwrap().push_str(text);
            rows
        })
    }

    #[test]
    fn every_row_fills_the_width_exactly() {
        let level = |price: &str, size: &str| json!({"price": price, "size": size});
        let data = json!({"asks": [level("50001.5", "0.5"), level("50002", "1200")], "bids": [level("50000", "2"), level("49999", "0.0001")]});
        let area = Area { x: 73, y: 22, width: 35, height: 9 };
        let mut out = String::new();
        ladder(&mut out, &area, &data, &data, 1);
        let trades = [Trade { t: 0, price: 50_000.0, size: 3.0, buy: true }, Trade { t: 9000, price: 50_001.0, size: 0.001, buy: false }];
        tape(&mut out, &area, &trades, 0);
        let rows = plain(&out);
        assert_eq!(rows.len(), 18, "{rows:#?}");
        for row in rows {
            assert_eq!(row.chars().count(), 35, "{row:?}");
        }
    }
}
