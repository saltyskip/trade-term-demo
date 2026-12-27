//! Indicators, one value per candle, with None where there isn't enough data
//! yet. The formulas match the ones in rex/blocks.lua.
use crate::chart::Candle;

pub type Line = Vec<Option<f64>>;

pub enum Panel {
    Rsi(Line),
    Macd { line: Line, signal: Line, bars: Line },
}

#[derive(Default)]
pub struct Studies {
    /// Drawn over the candles: name, and one or more lines in one color.
    pub overlays: Vec<(String, Vec<Line>)>,
    pub panels: Vec<(String, Panel)>,
    pub profile: bool,
}

const DAY: i64 = 86_400_000;

pub fn compute(candles: &[Candle], indicators: &[String], step_ms: i64) -> Studies {
    let mut studies = Studies::default();
    let closes: Line = candles.iter().map(|c| Some(c.c)).collect();
    for text in indicators {
        let (kind, n) = text.split_once(':').unwrap_or((text, ""));
        let n: usize = n.parse().unwrap_or(match kind {
            "rsi" => 14,
            _ => 20,
        });
        if n == 0 {
            continue;
        }
        match kind {
            "ema" => studies.overlays.push((format!("EMA {n}"), vec![ema(&closes, n)])),
            "sma" => studies.overlays.push((format!("SMA {n}"), vec![sma(candles, n)])),
            "bb" => studies.overlays.push((format!("BB {n}"), bands(candles, n))),
            "vwap" if step_ms < 4 * 3_600_000 => studies.overlays.push(("VWAP".into(), vec![vwap(candles)])),
            "vp" => studies.profile = true,
            "rsi" => studies.panels.push((format!("RSI {n}"), Panel::Rsi(rsi(candles, n)))),
            "macd" => {
                let minus = |a: &Line, b: &Line| -> Line { a.iter().zip(b).map(|(a, b)| Some((*a)? - (*b)?)).collect() };
                let line = minus(&ema(&closes, 12), &ema(&closes, 26));
                let signal = ema(&line, 9);
                let bars = minus(&line, &signal);
                studies.panels.push(("MACD 12 26 9".into(), Panel::Macd { line, signal, bars }));
            }
            _ => {}
        }
    }
    studies
}

fn sma(candles: &[Candle], n: usize) -> Line {
    let mut sum = 0.0;
    let values = candles.iter().enumerate().map(|(i, c)| {
        sum += c.c - if i >= n { candles[i - n].c } else { 0.0 };
        (i + 1 >= n).then(|| sum / n as f64)
    });
    values.collect()
}

fn ema(input: &Line, n: usize) -> Line {
    let (mut sum, mut seen, mut last) = (0.0, 0, None::<f64>);
    let values = input.iter().map(|value| {
        let value = (*value)?;
        seen += 1;
        if let Some(before) = last {
            last = Some(before + (value - before) * 2.0 / (n as f64 + 1.0));
        } else {
            sum += value;
            last = (seen == n).then(|| sum / n as f64);
        }
        last
    });
    values.collect()
}

fn bands(candles: &[Candle], n: usize) -> Vec<Line> {
    let middle = sma(candles, n);
    let spread: Line = middle.iter().enumerate().map(|(i, middle)| {
        let middle = (*middle)?;
        let sum: f64 = candles[i + 1 - n..=i].iter().map(|c| (c.c - middle).powi(2)).sum();
        Some(2.0 * (sum / n as f64).sqrt())
    }).collect();
    let edge = |sign: f64| middle.iter().zip(&spread).map(|(m, s)| Some((*m)? + sign * (*s)?)).collect();
    vec![edge(1.0), edge(-1.0)]
}

/// Starts over at midnight UTC. A day we only have part of is left out, since
/// its average would be wrong.
fn vwap(candles: &[Candle]) -> Line {
    let (mut day, mut whole, mut money, mut volume) = (None, false, 0.0, 0.0);
    let values = candles.iter().map(|c| {
        let today = c.t.div_euclid(DAY);
        if day != Some(today) {
            whole = day.is_some() || c.t % DAY == 0;
            (day, money, volume) = (Some(today), 0.0, 0.0);
        }
        money += (c.h + c.l + c.c) / 3.0 * c.v;
        volume += c.v;
        (whole && volume > 0.0).then(|| money / volume)
    });
    values.collect()
}

fn rsi(candles: &[Candle], n: usize) -> Line {
    let (mut gain, mut loss) = (0.0, 0.0);
    let size = n as f64;
    let values = (0..candles.len()).map(|i| {
        let change = if i == 0 { return None } else { candles[i].c - candles[i - 1].c };
        let (rise, fall) = (change.max(0.0), (-change).max(0.0));
        if i <= n {
            (gain, loss) = (gain + rise / size, loss + fall / size);
        } else {
            (gain, loss) = ((gain * (size - 1.0) + rise) / size, (loss * (size - 1.0) + fall) / size);
        }
        (i >= n).then(|| if gain + loss == 0.0 { 50.0 } else { 100.0 * gain / (gain + loss) })
    });
    values.collect()
}

/// Volume at each price between `lo` and `hi`, lowest first. Only a candle's
/// total is known, so it is spread evenly from its low to its high.
pub fn profile(candles: &[Candle], lo: f64, hi: f64, count: usize) -> Vec<f64> {
    let mut bins = vec![0.0; count];
    let height = (hi - lo) / count as f64;
    for c in candles {
        let range = (c.h - c.l).max(height * 1e-6);
        let at = |price: f64| (((price - lo) / height).max(0.0) as usize).min(count - 1);
        for (n, bin) in bins.iter_mut().enumerate().take(at(c.h) + 1).skip(at(c.l)) {
            let bottom = lo + n as f64 * height;
            let shared = (c.l + range).min(bottom + height) - c.l.max(bottom);
            *bin += c.v * (shared / range).clamp(0.0, 1.0);
        }
    }
    bins
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candles(closes: &[f64]) -> Vec<Candle> {
        closes.iter().enumerate().map(|(i, &c)| Candle { t: i as i64 * 60_000, o: c, h: c + 1.0, l: c - 1.0, c, v: 2.0 }).collect()
    }

    #[test]
    fn known_values() {
        let c = candles(&[1.0, 2.0, 3.0, 4.0, 2.0]);
        assert_eq!(sma(&c, 3), [None, None, Some(2.0), Some(3.0), Some(3.0)]);
        let closes = c.iter().map(|c| Some(c.c)).collect();
        assert_eq!(ema(&closes, 3), [None, None, Some(2.0), Some(3.0), Some(2.5)]);
        // Rises of 1, 1, 1, then a fall of 2: averages 2/3 and 2/3.
        let last = rsi(&c, 3)[4].unwrap();
        assert!((last - 50.0).abs() < 1e-9, "{last}");
        assert_eq!(vwap(&c)[2], Some(2.0));
    }

    #[test]
    fn a_profile_keeps_all_the_volume() {
        let c = candles(&[10.0, 12.0, 11.0]);
        let total: f64 = profile(&c, 9.0, 13.0, 7).iter().sum();
        assert!((total - 6.0).abs() < 1e-9, "{total}");
    }
}
