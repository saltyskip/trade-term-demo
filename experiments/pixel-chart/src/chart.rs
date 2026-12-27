//! Draws the chart into a bitmap. Candle geometry, colors and scale margins
//! follow TradingView's Lightweight Charts (Apache-2.0).
use crate::studies::{self, Line, Panel, Studies};
use std::collections::HashMap;
use tiny_skia::*;

pub struct Candle {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    pub v: f64,
}

const TEXT: [u8; 3] = [178, 181, 190];
const BRIGHT: [u8; 3] = [209, 212, 220];
const UP: [u8; 3] = [38, 166, 154];
const DOWN: [u8; 3] = [239, 83, 80];
pub const BACKGROUND: [u8; 3] = [19, 23, 34];
const LINES: [[u8; 3]; 4] = [[255, 152, 0], [41, 98, 255], [186, 104, 200], [255, 213, 79]];

/// What part of the data is showing. Distances are in bitmap pixels.
pub struct Camera {
    pub spacing: f64,
    /// From the newest candle to the right edge of the plot.
    pub right: f64,
    /// 1 fits the visible candles; larger stretches them.
    pub stretch: f64,
    pub shift: f64,
    pub auto: bool,
}

pub struct Layout {
    pub w: f64,
    pub h: f64,
    pub plot_w: f64,
    /// The bottom of the candles.
    pub plot_h: f64,
    /// The bottom of the panels under them, where the time axis starts.
    pub axis_y: f64,
    panel_h: f64,
    pub hi: f64,
    pub lo: f64,
    stretch: f64,
    shift: f64,
}

impl Camera {
    /// The same picture in a bitmap `k` times the size.
    pub fn scaled(&self, k: f64) -> Self {
        Self { spacing: self.spacing * k, right: self.right * k, shift: self.shift * k, ..*self }
    }
}

impl Layout {
    pub fn scaled(self, k: f64) -> Self {
        Self {
            w: self.w * k,
            h: self.h * k,
            plot_w: self.plot_w * k,
            plot_h: self.plot_h * k,
            axis_y: self.axis_y * k,
            panel_h: self.panel_h * k,
            shift: self.shift * k,
            ..self
        }
    }
    pub fn y(&self, price: f64) -> f64 {
        let fitted = self.plot_h * 0.2 + (self.hi - price) / (self.hi - self.lo) * self.plot_h * 0.62;
        let middle = self.plot_h / 2.0;
        middle + (fitted - middle) * self.stretch + self.shift
    }
    pub fn price(&self, y: f64) -> f64 {
        let middle = self.plot_h / 2.0;
        let fitted = middle + (y - self.shift - middle) / self.stretch;
        self.hi - (fitted - self.plot_h * 0.2) / (self.plot_h * 0.62) * (self.hi - self.lo)
    }
}

pub struct Fonts {
    font: fontdue::Font,
    glyphs: HashMap<(char, u32), (fontdue::Metrics, Vec<u8>)>,
}

impl Fonts {
    pub fn load() -> Option<Self> {
        let paths = [
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ];
        let bytes = paths.iter().find_map(|path| std::fs::read(path).ok())?;
        let font = fontdue::Font::from_bytes(bytes, Default::default()).ok()?;
        Some(Self { font, glyphs: HashMap::new() })
    }
    pub fn width(&self, text: &str, px: f64) -> f64 {
        text.chars().map(|c| self.font.metrics(c, px as f32).advance_width as f64).sum()
    }
    pub fn draw(&mut self, map: &mut Pixmap, text: &str, mut x: f64, baseline: f64, px: f64, color: [u8; 3]) {
        let (w, h) = (map.width() as i32, map.height() as i32);
        for c in text.chars() {
            let font = &self.font;
            let (metrics, bits) = self.glyphs.entry((c, px as u32)).or_insert_with(|| font.rasterize(c, px as f32));
            let left = x.round() as i32 + metrics.xmin;
            let top = baseline.round() as i32 - metrics.height as i32 - metrics.ymin;
            let data = map.data_mut();
            for (i, &alpha) in bits.iter().enumerate() {
                let (px, py) = (left + (i % metrics.width) as i32, top + (i / metrics.width) as i32);
                if alpha == 0 || px < 0 || py < 0 || px >= w || py >= h {
                    continue;
                }
                let at = ((py * w + px) * 4) as usize;
                for q in 0..3 {
                    let (new, old, a) = (color[q] as u32, data[at + q] as u32, alpha as u32);
                    data[at + q] = ((new * a + old * (255 - a)) / 255) as u8;
                }
                data[at + 3] = 255;
            }
            x += metrics.advance_width as f64;
        }
    }
}

fn paint(c: [u8; 3], alpha: u8) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(c[0], c[1], c[2], alpha);
    paint.anti_alias = false;
    paint
}

fn rect(map: &mut Pixmap, x: f64, y: f64, w: f64, h: f64, paint: &Paint) {
    if w > 0.0 && h > 0.0 && let Some(r) = Rect::from_xywh(x as f32, y as f32, w as f32, h as f32) {
        map.fill_rect(r, paint, Transform::identity(), None);
    }
}

/// Whole pixels, and odd or even like the wick, so the wick is centered.
fn body_width(spacing: f64, ratio: f64) -> f64 {
    let css = spacing / ratio;
    let width = if (2.5..=4.0).contains(&css) {
        (3.0 * ratio).floor()
    } else {
        let share = 1.0 - 0.2 * (css.max(4.0) - 4.0).atan() / std::f64::consts::FRAC_PI_2;
        (spacing * share).floor()
    };
    let width = width.min(spacing.floor()).max(1.0);
    if width >= 2.0 && width % 2.0 != ratio.floor() % 2.0 { width - 1.0 } else { width }
}

pub fn number(n: f64, decimals: usize) -> String {
    let text = format!("{:.*}", decimals, n.abs());
    let (whole, rest) = text.split_at(text.find('.').unwrap_or(text.len()));
    let mut out = String::from(if n < 0.0 { "-" } else { "" });
    for (i, c) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out + rest
}

pub fn local(t: i64) -> libc::tm {
    let seconds = t / 1000;
    let mut tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&seconds, &mut tm) };
    tm
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

pub fn moment(t: i64) -> String {
    let tm = local(t);
    format!("{} {} '{:02}  {:02}:{:02}", tm.tm_mday, MONTHS[tm.tm_mon as usize], tm.tm_year % 100, tm.tm_hour, tm.tm_min)
}

pub struct Scene<'a> {
    pub title: &'a str,
    pub candles: &'a [Candle],
    pub studies: &'a Studies,
    pub levels: &'a [f64],
    pub step_ms: i64,
    pub decimals: usize,
    pub status: &'a str,
}

pub fn draw(map: &mut Pixmap, fonts: &mut Fonts, camera: &Camera, scene: &Scene, ratio: f64) -> Layout {
    let (w, h) = (map.width() as f64, map.height() as f64);
    let line = ratio.floor().max(1.0);
    let size = 12.0 * ratio;
    let candles = scene.candles;
    let studies = scene.studies;
    let (plot_w, axis_y) = (w - (72.0 * ratio).round(), h - (28.0 * ratio).round());
    let panel_h = (axis_y * (0.5 / studies.panels.len().max(1) as f64).min(0.2)).round();
    let plot_h = axis_y - panel_h * studies.panels.len() as f64;
    let [r, g, b] = BACKGROUND;
    map.fill(Color::from_rgba8(r, g, b, 255));
    let last = candles.len() as f64 - 1.0;
    let x_of = |i: usize| (plot_w - camera.right - (last - i as f64) * camera.spacing).round();
    let from = (last - (plot_w - camera.right) / camera.spacing - 1.0).floor().max(0.0) as usize;
    let to = ((last + camera.right / camera.spacing + 1.0).ceil().max(0.0) as usize + 1).min(candles.len());
    let visible = from.min(to)..to;

    let seen = &candles[visible.clone()];
    let (mut hi, mut lo) = seen.iter().fold((f64::MIN, f64::MAX), |(hi, lo), c| (hi.max(c.h), lo.min(c.l)));
    if seen.is_empty() {
        (hi, lo) = (1.0, 0.0);
    }
    if hi - lo < 1e-9 {
        (hi, lo) = (hi + 1.0, lo - 1.0);
    }
    let layout = Layout { w, h, plot_w, plot_h, axis_y, panel_h, hi, lo, stretch: camera.stretch, shift: camera.shift };
    let grid = paint([42, 46, 57], 255);

    // Price axis.
    let wanted = (layout.price(0.0) - layout.price(plot_h)) / (plot_h / (46.0 * ratio));
    let magnitude = 10f64.powf(wanted.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0].iter().map(|k| k * magnitude).find(|s| *s >= wanted).unwrap_or(magnitude * 10.0);
    let mut price = (layout.price(plot_h) / step).ceil() * step;
    while layout.y(price) > 0.0 {
        let y = layout.y(price).round();
        rect(map, 0.0, y, plot_w, line, &grid);
        if y > size && y < plot_h - size / 2.0 {
            fonts.draw(map, &number(price, scene.decimals), plot_w + 10.0 * ratio, y + size * 0.36, size, TEXT);
        }
        price += step;
    }

    // Time axis.
    const MINUTE: i64 = 60_000;
    let steps = [1, 5, 15, 30, 60, 120, 180, 360, 720, 1440, 2880, 5760, 10080, 20160, 43200].map(|m| m * MINUTE);
    let room = 96.0 * ratio / camera.spacing * scene.step_ms as f64;
    let every = steps.into_iter().find(|s| *s as f64 >= room && *s >= scene.step_ms).unwrap_or(86400 * MINUTE);
    for i in visible.clone() {
        let tm = local(candles[i].t);
        let x = x_of(i);
        if (candles[i].t + tm.tm_gmtoff * 1000).rem_euclid(every) != 0 || x >= plot_w {
            continue;
        }
        rect(map, x, 0.0, line, axis_y, &grid);
        let midnight = tm.tm_hour == 0 && tm.tm_min == 0;
        let label = match (midnight || every >= 1440 * MINUTE, tm.tm_mday) {
            (true, 1) => MONTHS[tm.tm_mon as usize].to_string(),
            (true, _) if every >= 20160 * MINUTE => format!("{} {}", tm.tm_mday, MONTHS[tm.tm_mon as usize]),
            (true, day) => day.to_string(),
            _ => format!("{:02}:{:02}", tm.tm_hour, tm.tm_min),
        };
        let color = if midnight { BRIGHT } else { TEXT };
        let x = x - fonts.width(&label, size) / 2.0;
        if x > 0.0 && x + fonts.width(&label, size) < plot_w {
            fonts.draw(map, &label, x, axis_y + 18.0 * ratio, size, color);
        }
    }

    // Volume by price, behind the candles, against the axis it describes.
    if studies.profile && !seen.is_empty() {
        let count = ((layout.y(lo) - layout.y(hi)) / (7.0 * ratio)).clamp(4.0, 400.0) as usize;
        let bins = studies::profile(seen, lo, hi, count);
        let most = bins.iter().copied().fold(1e-12, f64::max);
        let (bar, peak) = (paint([80, 96, 130], 80), paint([110, 130, 175], 150));
        for (n, volume) in bins.iter().enumerate() {
            let edge = |n: usize| layout.y(lo + (hi - lo) * n as f64 / count as f64).round().clamp(0.0, plot_h);
            let (top, wide) = (edge(n + 1), (volume / most * plot_w * 0.22).round());
            rect(map, plot_w - wide, top, wide, edge(n) - top - line, if *volume == most { &peak } else { &bar });
        }
    }

    // Candles, clipped by hand to the plot.
    let body = body_width(camera.spacing, ratio);
    let wick = line.min(body.max(1.0));
    let most = seen.iter().map(|c| c.v).fold(1e-12, f64::max);
    let paints = [UP, DOWN].map(|c| (paint(c, 255), paint(c, 90)));
    let clip = |y: f64| y.clamp(0.0, plot_h);
    for i in visible.clone() {
        let (candle, x) = (&candles[i], x_of(i));
        let left = x - (body * 0.5).floor();
        if left >= plot_w {
            continue;
        }
        let width = body.min(plot_w - left);
        let (solid, soft) = &paints[usize::from(candle.c < candle.o)];
        let tall = (candle.v / most * plot_h * 0.15).round();
        rect(map, left, plot_h - tall, width, tall, soft);
        let y = |price: f64| layout.y(price).round();
        let (top, bottom) = (y(candle.o.max(candle.c)), y(candle.o.min(candle.c)));
        let wick_x = x - (wick * 0.5).floor();
        if wick_x + wick <= plot_w {
            let (high, low) = (clip(y(candle.h)), clip(y(candle.l)));
            rect(map, wick_x, high, wick, low - high, solid);
        }
        rect(map, left, clip(top), width, clip(bottom + 1.0) - clip(top), solid);
    }

    let curve = |map: &mut Pixmap, values: &Line, color: [u8; 3], y: &dyn Fn(f64) -> f64| {
        let mut path = PathBuilder::new();
        for i in visible.clone().filter(|i| x_of(*i) <= plot_w) {
            let Some(value) = values[i] else { continue };
            let (x, y) = (x_of(i) as f32, y(value) as f32);
            if path.is_empty() { path.move_to(x, y) } else { path.line_to(x, y) }
        }
        let stroke = Stroke { width: (1.5 * ratio) as f32, line_join: LineJoin::Round, ..Default::default() };
        let mut ink = paint(color, 255);
        ink.anti_alias = true;
        if let Some(path) = path.finish() {
            map.stroke_path(&path, &ink, &stroke, Transform::identity(), None);
        }
    };
    for (n, (_, lines)) in studies.overlays.iter().enumerate() {
        for values in lines {
            curve(map, values, LINES[n % 4], &|value| layout.y(value).clamp(0.0, plot_h));
        }
    }

    // Panels, each with its own scale.
    for (n, (_, panel)) in studies.panels.iter().enumerate() {
        let top = plot_h + panel_h * n as f64;
        let pad = 8.0 * ratio;
        let mark = |map: &mut Pixmap, fonts: &mut Fonts, y: f64, text: &str| {
            let mut x = 0.0;
            while x < plot_w {
                rect(map, x, y.round(), (4.0 * ratio).min(plot_w - x), line, &grid);
                x += 8.0 * ratio;
            }
            fonts.draw(map, text, plot_w + 10.0 * ratio, y + size * 0.33, 10.0 * ratio, TEXT);
        };
        match panel {
            Panel::Rsi(values) => {
                let y = |value: f64| top + pad + (100.0 - value) / 100.0 * (panel_h - 2.0 * pad);
                rect(map, 0.0, y(70.0), plot_w, y(30.0) - y(70.0), &paint([126, 87, 194], 22));
                mark(map, fonts, y(70.0), "70");
                mark(map, fonts, y(30.0), "30");
                curve(map, values, [149, 117, 205], &y);
            }
            Panel::Macd { line: main, signal, bars } => {
                let shown = visible.clone().flat_map(|i| [main[i], signal[i], bars[i]]).flatten();
                let most = shown.fold(1e-12, |most: f64, v| most.max(v.abs()));
                let y = |value: f64| top + panel_h / 2.0 - value / most * (panel_h / 2.0 - pad);
                mark(map, fonts, y(0.0), "0");
                for i in visible.clone() {
                    let (Some(value), left) = (bars[i], x_of(i) - (body * 0.5).floor()) else { continue };
                    let (from, to) = (y(value.max(0.0)).round(), y(value.min(0.0)).round());
                    let ink = &paints[usize::from(value < 0.0)].1;
                    rect(map, left, from, body.min(plot_w - left), (to - from).max(line), ink);
                }
                curve(map, main, LINES[1], &y);
                curve(map, signal, LINES[0], &y);
            }
        }
        rect(map, 0.0, top, w, line, &grid);
    }

    // Axis borders, over anything that ran past the plot.
    rect(map, 0.0, axis_y, plot_w, line, &grid);
    rect(map, plot_w, 0.0, line, h, &grid);

    let mut tag = |map: &mut Pixmap, price: f64, color: [u8; 3], dash: f64| {
        let y = layout.y(price).round();
        if y < 0.0 || y > plot_h {
            return;
        }
        let ink = paint(color, 255);
        let mut x = 0.0;
        while x < plot_w {
            rect(map, x, y, dash.min(plot_w - x), line, &ink);
            x += dash * 2.5;
        }
        let half = 10.0 * ratio;
        rect(map, plot_w + line, y - half, w - plot_w, half * 2.0, &ink);
        fonts.draw(map, &number(price, scene.decimals), plot_w + 10.0 * ratio, y + size * 0.36, size, [255; 3]);
    };
    for &level in scene.levels {
        tag(map, level, [110, 64, 201], 6.0 * ratio);
    }
    if let Some(candle) = candles.last() {
        tag(map, candle.c, if candle.c >= candle.o { UP } else { DOWN }, line);
    }

    fonts.draw(map, scene.title, 12.0 * ratio, 23.0 * ratio, 15.0 * ratio, BRIGHT);
    let x = plot_w - fonts.width(scene.status, 10.0 * ratio) - 10.0 * ratio;
    fonts.draw(map, scene.status, x, 18.0 * ratio, 10.0 * ratio, TEXT);
    layout
}

/// Numbers for the candle under the pointer. They are apart from the chart so
/// that moving the pointer only has to replace this small piece of it.
pub struct Readout {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// Baseline from the top of the readout, size, color, text.
    lines: Vec<(f64, f64, [u8; 3], String)>,
}

impl Readout {
    /// `left` and `top` are where the readout starts in the bitmap.
    pub fn draw(&self, map: &mut Pixmap, fonts: &mut Fonts, left: f64, top: f64, ratio: f64) {
        for (baseline, size, color, text) in &self.lines {
            fonts.draw(map, text, left + 12.0 * ratio, top + baseline, *size, *color);
        }
    }
}

/// Always the same number of them, in the same places, for one layout.
pub fn readouts(layout: &Layout, scene: &Scene, hovered: Option<usize>, ratio: f64) -> Vec<Readout> {
    let candles = scene.candles;
    let Some(at) = hovered.filter(|i| *i < candles.len()).or(candles.len().checked_sub(1)) else { return vec![] };
    let show = |line: &Line, decimals| line.get(at).copied().flatten().map_or("–".into(), |v| number(v, decimals));
    let c = &candles[at];
    let n = |value| number(value, scene.decimals);
    let before = if at > 0 { candles[at - 1].c } else { c.o };
    let text = format!(
        "O {}  H {}  L {}  C {}  {:+.2}%   Vol {}",
        n(c.o), n(c.h), n(c.l), n(c.c), (c.c / before - 1.0) * 100.0, number(c.v, 1)
    );
    let mut lines = vec![(14.0 * ratio, 12.0 * ratio, if c.c >= c.o { UP } else { DOWN }, text)];
    for (n, (name, values)) in scene.studies.overlays.iter().enumerate() {
        let values: Vec<String> = values.iter().map(|line| show(line, scene.decimals)).collect();
        lines.push(((32.0 + 17.0 * n as f64) * ratio, 12.0 * ratio, LINES[n % 4], format!("{name}  {}", values.join("  "))));
    }
    let h = ((20.0 + 17.0 * (lines.len() - 1) as f64) * ratio).min(layout.plot_h - 29.0 * ratio);
    let w = (480.0 * ratio).min(layout.plot_w).floor();
    let mut all = vec![Readout { x: 0.0, y: 29.0 * ratio, w, h: h.max(1.0), lines }];
    for (n, (name, panel)) in scene.studies.panels.iter().enumerate() {
        let decimals = scene.decimals.max(1);
        let text = match panel {
            Panel::Rsi(values) => show(values, 1),
            Panel::Macd { line, signal, .. } => format!("{}  {}", show(line, decimals), show(signal, decimals)),
        };
        let y = layout.plot_h + layout.panel_h * n as f64 + 3.0 * ratio;
        let lines = vec![(13.0 * ratio, 11.0 * ratio, TEXT, format!("{name}  {text}"))];
        all.push(Readout { x: 0.0, y, w: (260.0 * ratio).min(layout.plot_w).floor(), h: 18.0 * ratio, lines });
    }
    all
}

/// Copies a part of a bitmap.
pub fn crop(map: &Pixmap, x: f64, y: f64, w: f64, h: f64) -> Option<Pixmap> {
    IntRect::from_xywh(x as i32, y as i32, w as u32, h as u32).and_then(|part| map.clone_rect(part))
}

/// A filled label for the crosshair.
pub fn label(fonts: &mut Fonts, text: &str, w: f64, ratio: f64) -> Pixmap {
    let mut map = Pixmap::new(w as u32, (20.0 * ratio) as u32).expect("a label has a size");
    map.fill(Color::from_rgba8(54, 58, 69, 255));
    let x = (10.0 * ratio).min((w - fonts.width(text, 12.0 * ratio)) / 2.0).max(0.0);
    fonts.draw(&mut map, text, x, 14.3 * ratio, 12.0 * ratio, [255; 3]);
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candle_bodies_fit_their_slot_and_center_the_wick() {
        for tenth in 10..800 {
            let spacing = tenth as f64 / 10.0;
            let body = body_width(spacing, 2.0);
            assert!(body >= 1.0 && body <= spacing.max(1.0), "{spacing}: {body}");
            assert!(body < 2.0 || body % 2.0 == 0.0, "{spacing}: {body}");
        }
    }

    #[test]
    fn a_price_and_its_position_agree() {
        let layout = Layout { w: 1e3, h: 8e2, plot_w: 9e2, plot_h: 7e2, axis_y: 7e2, panel_h: 0.0, hi: 110.0, lo: 90.0, stretch: 1.7, shift: -40.0 };
        assert!((layout.price(layout.y(101.5)) - 101.5).abs() < 1e-9);
        let y = layout.y(101.5);
        let double = layout.scaled(2.0);
        assert!((double.y(101.5) - 2.0 * y).abs() < 1e-9);
        assert_eq!(number(-1234567.891, 2), "-1,234,567.89");
    }
}
