//! Usage: pixel-chart [VIEW]. Shows one OpenTrade view, drawn as pixels with
//! the Kitty graphics protocol and driven by the mouse.
mod chart;
mod pack;
mod side;
mod studies;

use base64::{Engine, engine::general_purpose::STANDARD};
use chart::{Camera, Candle, Fonts, Layout, Readout, Scene};
use serde_json::{Value, json};
use side::{Area, Trade};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use tiny_skia::Pixmap;

type Fail = Box<dyn std::error::Error>;

enum Event {
    Input(Vec<u8>),
    Data(Value),
    Lost,
    /// The terminal has gone, as when its pane is closed.
    Closed,
}

const INTERVALS: [(&str, i64); 6] =
    [("1m", 60_000), ("5m", 300_000), ("15m", 900_000), ("1h", 3_600_000), ("4h", 14_400_000), ("1d", 86_400_000)];
/// Two images take turns, so one is always up while the next one loads.
const FRAMES: [u32; 2] = [101, 102];
/// Above this many pixels, frames in motion are drawn at half resolution.
const SHARP_LIMIT: f64 = 2.5e6;
/// How long after the last movement the sharp frame comes.
const SETTLE: Duration = Duration::from_millis(120);
const CROSS_V: u32 = 103;
const CROSS_H: u32 = 104;
const TAG_PRICE: u32 = 105;
const TAG_TIME: u32 = 106;
/// And the ones after it, one per readout.
const READOUTS: u32 = 110;

struct Terminal {
    saved: libc::termios,
}

impl Terminal {
    fn enter() -> Result<Self, Fail> {
        let mut saved = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut saved) } != 0 {
            return Err("this needs a terminal".into());
        }
        let mut raw = saved;
        unsafe {
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(0, libc::TCSANOW, &raw);
        }
        // Alternate screen, no cursor, every mouse move, positions in pixels.
        write(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[?1003h\x1b[?1006h\x1b[?1016h\x1b[?1016$p\x1b[14t")?;
        Ok(Self { saved })
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = write(b"\x1b_Ga=d,d=A,q=2\x1b\\\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?25h\x1b[?1049l");
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.saved) };
    }
}

fn write(bytes: &[u8]) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()
}

/// One line per frame to the file named by PIXEL_CHART_LOG, for measuring.
fn log(line: std::fmt::Arguments) {
    if let Ok(path) = std::env::var("PIXEL_CHART_LOG")
        && let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path)
    {
        let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_millis();
        let _ = writeln!(file, "{now} {line}");
    }
}

fn window() -> (u16, u16, u16, u16) {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut size) };
    (size.ws_col, size.ws_row, size.ws_xpixel, size.ws_ypixel)
}

/// Appends an image upload. `reply` asks the terminal to say when it has it.
fn upload(out: &mut Vec<u8>, id: u32, map: &Pixmap, alpha: bool, place: &str, reply: bool) {
    let keep = if alpha { 4 } else { 3 };
    let text = STANDARD.encode(pack::zlib(map.data(), keep));
    out.reserve(text.len() + text.len() / 200 + 256);
    let quiet = if reply { 0 } else { 2 };
    let head = format!("a=T,i={id},p=1,f={},o=z,s={},v={},C=1,q={quiet},{place}", keep * 8, map.width(), map.height());
    let pieces: Vec<&[u8]> = text.as_bytes().chunks(4096).collect();
    for (n, piece) in pieces.iter().enumerate() {
        let more = u8::from(n + 1 < pieces.len());
        let keys = if n == 0 { format!("{head},m={more}") } else { format!("m={more}") };
        write!(out, "\x1b_G{keys};").expect("writing to memory");
        out.extend_from_slice(piece);
        out.extend_from_slice(b"\x1b\\");
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Drag {
    Pan,
    PriceAxis,
    TimeAxis,
}

struct App {
    view: String,
    socket: UnixStream,
    fonts: Fonts,
    camera: Camera,
    candles: Vec<Candle>,
    market: String,
    interval: String,
    indicators: Vec<String>,
    levels: Vec<f64>,
    decimals: usize,
    data: Value,
    book: Value,
    grouping: u64,
    trades: Vec<Trade>,
    /// Something in the text parts changed.
    text_dirty: bool,
    /// Save the next frame as a PNG.
    snapshot: bool,
    studies: studies::Studies,
    studies_old: bool,
    /// Prices changed, which can wait a moment, unlike `dirty`.
    ticked: bool,
    drawn: Instant,
    pointed: Instant,
    hovered: Option<usize>,
    /// The chart behind each readout, in the frame that is showing.
    behind: Vec<Pixmap>,
    readouts_dirty: bool,
    text_drawn: Instant,
    /// Reused, because a fresh one this big is slow to get.
    map: Option<Pixmap>,
    moved: Instant,
    /// What is on screen is the half resolution version.
    coarse: bool,
    pack_ms: f64,
    /// Panning by itself, to see how fast it can go.
    demo: Option<Instant>,
    notice: String,
    lost: bool,
    size: (u16, u16, u16, u16),
    pixel_mouse: bool,
    layout: Option<Layout>,
    mouse: Option<(f64, f64)>,
    drag: Option<(Drag, f64, f64)>,
    pressed: Option<(Instant, Drag)>,
    dirty: bool,
    cross_dirty: bool,
    cross_ready: bool,
    frame: usize,
    /// When the frame we are waiting for was sent.
    waiting: Option<Instant>,
    asked_from: i64,
    // What the corner shows.
    times: Vec<Instant>,
    draw_ms: f64,
    trip_ms: f64,
    kilobytes: usize,
    answered: bool,
}

impl App {
    fn step(&self) -> i64 {
        INTERVALS.iter().find(|(name, _)| *name == self.interval).map_or(300_000, |(_, ms)| *ms)
    }

    fn ratio(&self) -> f64 {
        if self.cell().0 >= 13.0 { 2.0 } else { 1.0 }
    }

    fn cell(&self) -> (f64, f64) {
        let (columns, rows, w, h) = self.size;
        ((w / columns.max(1)) as f64, (h / rows.max(1)) as f64)
    }

    /// Columns for the book and trades, which are text to the right of the
    /// chart. The first row is text too.
    fn side_width(&self) -> usize {
        match self.size.0 {
            170.. => 72,
            88.. => 35,
            _ => 0,
        }
    }

    /// The chart's size in cells.
    fn chart_cells(&self) -> (f64, f64) {
        let side = self.side_width();
        let columns = self.size.0 as usize - if side > 0 { side + 1 } else { 0 };
        (columns as f64, self.size.1.saturating_sub(1) as f64)
    }

    fn draw_text(&mut self) -> Result<(), Fail> {
        (self.text_dirty, self.text_drawn) = (false, Instant::now());
        let (columns, rows) = (self.size.0 as usize, self.size.1 as usize);
        let now = std::time::UNIX_EPOCH.elapsed()?.as_millis() as i64;
        let day_ago = now - 86_400_000;
        // Only when the candles reach back that far, at a useful resolution.
        let range = (self.step() <= 3_600_000 && self.candles.first().is_some_and(|c| c.t <= day_ago)).then(|| {
            let day = self.candles.iter().rev().take_while(|c| c.t >= day_ago);
            day.fold((f64::MIN, f64::MAX), |(high, low), c| (high.max(c.h), low.min(c.l)))
        });
        let mut out = String::from("\x1b[?2026h");
        side::stats(&mut out, &Area { x: 1, y: 1, width: columns, height: 1 }, &self.data, range, self.decimals, now);
        let width = self.side_width();
        if width > 0 && rows > 8 {
            let (x, height) = (columns - width + 1, rows - 1);
            let (ladder, tape) = if width > 35 {
                (Area { x, y: 2, width: 35, height }, Area { x: x + 37, y: 2, width: 35, height })
            } else {
                let top = (height * 6 / 10).min(43);
                (Area { x, y: 2, width, height: top }, Area { x, y: 2 + top, width, height: height - top })
            };
            let book = if self.grouping > 1 { &self.book } else { &self.data };
            side::ladder(&mut out, &ladder, &self.data, book, self.grouping);
            side::tape(&mut out, &tape, &self.trades, self.decimals);
        }
        out.push_str("\x1b[?2026l");
        Ok(write(out.as_bytes())?)
    }

    fn send(&mut self, message: Value) -> Result<(), Fail> {
        Ok(self.socket.write_all(format!("{message}\n").as_bytes())?)
    }

    fn data(&mut self, message: Value) {
        match message["type"].as_str() {
            Some("views") => {
                let views = message["views"].as_array();
                let Some(view) = views.and_then(|all| all.iter().find(|v| v["id"] == self.view.as_str())) else {
                    self.notice = format!("there is no view called {}", self.view);
                    self.dirty = true;
                    return;
                };
                let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
                let (market, interval) = (text(&view["markets"][0]), text(&view["interval"]));
                if (&market, &interval) != (&self.market, &self.interval) {
                    self.candles.clear();
                    self.asked_from = i64::MAX;
                    if market != self.market {
                        (self.data, self.book) = (Value::Null, Value::Null);
                        self.trades.clear();
                    }
                    self.reset();
                    (self.market, self.interval) = (market, interval);
                }
                let grouping = view["grouping"].as_u64().unwrap_or(1);
                if grouping != self.grouping {
                    (self.grouping, self.book) = (grouping, Value::Null);
                }
                self.text_dirty = true;
                self.indicators = view["indicators"].as_array().into_iter().flatten().map(text).collect();
                let levels = view["levels"].as_array().into_iter().flatten();
                self.levels = levels.filter_map(|level| text(&level["price"]).parse().ok()).collect();
            }
            Some("market") if message["market"] == self.market.as_str() => {
                (self.data, self.text_dirty) = (message, true);
                return;
            }
            Some("book") if message["market"] == self.market.as_str() && message["grouping"] == self.grouping => {
                (self.book, self.text_dirty) = (message, true);
                return;
            }
            Some("trades") if message["market"] == self.market.as_str() => {
                if message["reset"] == true {
                    self.trades.clear();
                }
                self.trades.extend(message["trades"].as_array().into_iter().flatten().filter_map(|t| {
                    let (price, size) = (side::parse(&t["price"])?, side::parse(&t["size"])?);
                    Some(Trade { t: t["t"].as_i64()?, price, size, buy: t["buy"].as_bool()? })
                }));
                let extra = self.trades.len().saturating_sub(300);
                self.trades.drain(..extra);
                self.text_dirty = true;
                return;
            }
            Some("candles") if !self.candles.is_empty() && self.same_series(&message) => {
                let before = self.candles.len();
                self.merge(&message);
                (self.studies_old, self.ticked) = (true, true);
                // Every candle just moved, so what is under the pointer changed.
                self.dirty |= self.candles.len() != before;
                return;
            }
            Some("candles") if self.same_series(&message) => self.merge(&message),
            Some("error") => self.notice = message["message"].as_str().unwrap_or("error").to_string(),
            _ => return,
        }
        (self.dirty, self.studies_old) = (true, true);
    }

    fn same_series(&self, message: &Value) -> bool {
        message["market"] == self.market.as_str() && message["interval"] == self.interval.as_str()
    }

    fn merge(&mut self, message: &Value) {
        let field = |c: &Value, key: &str| c[key].as_str().and_then(|text| text.parse::<f64>().ok());
        for c in message["candles"].as_array().into_iter().flatten() {
            let decimals = c["c"].as_str().and_then(|text| text.trim_end_matches('0').split_once('.')).map_or(0, |(_, d)| d.len());
            self.decimals = if self.candles.is_empty() { decimals } else { self.decimals.max(decimals) };
            let (Some(t), Some(o), Some(h), Some(l), Some(close), Some(v)) =
                (c["t"].as_i64(), field(c, "o"), field(c, "h"), field(c, "l"), field(c, "c"), field(c, "v"))
            else {
                continue;
            };
            let candle = Candle { t, o, h, l, c: close, v };
            match self.candles.binary_search_by_key(&t, |c| c.t) {
                Ok(at) => self.candles[at] = candle,
                Err(at) => {
                    // Hold still when looking at the past.
                    if at == self.candles.len() && at > 0 && self.camera.right < 0.0 {
                        self.camera.right -= self.camera.spacing;
                    }
                    self.candles.insert(at, candle);
                }
            }
        }
    }

    fn reset(&mut self) {
        let ratio = self.ratio();
        self.camera = Camera { spacing: 8.0 * ratio, right: 60.0 * ratio, stretch: 1.0, shift: 0.0, auto: true };
        self.dirty = true;
    }

    fn pan(&mut self, dx: f64) {
        self.camera.right -= dx;
        self.limit();
    }

    fn zoom(&mut self, factor: f64, x: f64) {
        let Some(layout) = &self.layout else { return };
        let ratio = self.ratio();
        let spacing = (self.camera.spacing * factor).clamp(0.5 * ratio, 120.0 * ratio);
        // Keep whatever is under the pointer under the pointer.
        let from_last = (layout.plot_w - self.camera.right - x) / self.camera.spacing;
        self.camera.right = layout.plot_w - x - from_last * spacing;
        self.camera.spacing = spacing;
        self.limit();
    }

    fn limit(&mut self) {
        self.dirty = true;
        self.moved = Instant::now();
        let Some(layout) = &self.layout else { return };
        let width = self.candles.len() as f64 * self.camera.spacing;
        let least = layout.plot_w - width - layout.plot_w * 0.5;
        self.camera.right = self.camera.right.clamp((-width + 40.0).min(least), layout.plot_w * 0.8).max(-width + 40.0);
        // Fetch more before the old end comes into view.
        let left = self.candles.len() as f64 - (layout.plot_w - self.camera.right) / self.camera.spacing;
        if let Some(first) = self.candles.first().map(|c| c.t)
            && left < 200.0
            && first < self.asked_from
        {
            self.asked_from = first;
            let from = first - 1000 * self.step();
            let request = json!({"op": "history", "market": self.market, "interval": self.interval, "from_ms": from.max(0)});
            if self.send(request).is_err() {
                self.lost = true;
            }
        }
    }

    fn zone(&self, x: f64, y: f64) -> Drag {
        match &self.layout {
            Some(l) if x >= l.plot_w => Drag::PriceAxis,
            Some(l) if y >= l.axis_y => Drag::TimeAxis,
            _ => Drag::Pan,
        }
    }

    fn mouse(&mut self, button: u32, x: f64, y: f64, down: bool) {
        // From the chart's corner, which is below the first row.
        let y = y - self.cell().1;
        let outside = self.layout.as_ref().is_none_or(|l| x >= l.w || y < 0.0);
        if outside && self.drag.is_none() {
            self.cross_dirty |= self.mouse.take().is_some();
            return;
        }
        self.mouse = Some((x, y));
        self.pointed = Instant::now();
        self.cross_dirty = true;
        match button & !(4 | 8 | 16) {
            64 => self.zoom(1.06, x),
            65 => self.zoom(1.0 / 1.06, x),
            66 => self.pan(12.0 * self.ratio()),
            67 => self.pan(-12.0 * self.ratio()),
            0 if down => {
                let zone = self.zone(x, y);
                if self.pressed.is_some_and(|(at, before)| before == zone && at.elapsed() < Duration::from_millis(350)) {
                    match zone {
                        Drag::PriceAxis => (self.camera.stretch, self.camera.shift, self.camera.auto) = (1.0, 0.0, true),
                        _ => self.reset(),
                    }
                }
                self.pressed = Some((Instant::now(), zone));
                self.drag = Some((zone, x, y));
                self.dirty = true;
            }
            0..=3 if !down => self.drag = None,
            32 => {
                let Some((zone, from_x, from_y)) = self.drag else { return };
                let (dx, dy) = (x - from_x, y - from_y);
                match zone {
                    Drag::Pan => {
                        self.pan(dx);
                        if !self.camera.auto {
                            self.camera.shift += dy;
                        }
                    }
                    Drag::PriceAxis => {
                        self.camera.auto = false;
                        let factor = (-dy / (150.0 * self.ratio())).exp();
                        self.camera.stretch = (self.camera.stretch * factor).clamp(0.05, 50.0);
                        self.moved = Instant::now();
                    }
                    Drag::TimeAxis => {
                        let right = self.layout.as_ref().map_or(0.0, |l| l.plot_w);
                        self.zoom((-dx / (200.0 * self.ratio())).exp(), right);
                    }
                }
                self.drag = Some((zone, x, y));
                self.dirty = true;
            }
            _ => {}
        }
    }

    /// False means quit.
    fn key(&mut self, key: &[u8]) -> Result<bool, Fail> {
        let middle = self.layout.as_ref().map_or(0.0, |l| l.plot_w / 2.0);
        match key {
            b"q" | b"\x03" => return Ok(false),
            b"+" | b"=" => self.zoom(1.2, middle),
            b"-" => self.zoom(1.0 / 1.2, middle),
            b"\x1b[D" => self.pan(middle / 4.0),
            b"\x1b[C" => self.pan(-middle / 4.0),
            b"0" | b"\x1b[F" => self.reset(),
            b"b" => self.demo = Some(Instant::now()),
            b"s" => (self.snapshot, self.dirty) = (true, true),
            b"g" => {
                let steps = [1, 2, 5, 10, 100, 1000];
                let at = steps.iter().position(|n| *n == self.grouping).unwrap_or(0);
                let next = steps[(at + 1) % steps.len()];
                self.send(json!({"op": "view_change", "id": self.view, "change": {"grouping": next}}))?;
            }
            b"[" | b"]" => {
                let at = INTERVALS.iter().position(|(name, _)| *name == self.interval).unwrap_or(1);
                let next = if key == b"]" { (at + 1).min(5) } else { at.saturating_sub(1) };
                self.send(json!({"op": "view_change", "id": self.view, "change": {"interval": INTERVALS[next].0}}))?;
            }
            _ => {}
        }
        Ok(true)
    }

    fn input(&mut self, buffer: &mut Vec<u8>) -> Result<bool, Fail> {
        while !buffer.is_empty() {
            let used = if buffer.starts_with(b"\x1b_G") {
                let Some(end) = find(buffer, b"\x1b\\") else { break };
                let reply = String::from_utf8_lossy(&buffer[3..end]).into_owned();
                self.answered = true;
                if let Some(sent) = self.waiting.take() {
                    self.trip_ms = sent.elapsed().as_secs_f64() * 1e3;
                }
                log(format_args!("trip {:.1} draw {:.1} pack {:.1} kb {} coarse {} {reply}", self.trip_ms, self.draw_ms, self.pack_ms, self.kilobytes, self.coarse));
                if !reply.ends_with(";OK") {
                    self.notice = format!("image refused: {reply}");
                }
                end + 2
            } else if buffer.starts_with(b"\x1b[") {
                let Some(end) = buffer[2..].iter().position(|b| (0x40..=0x7e).contains(b)).map(|n| n + 2) else { break };
                let body = String::from_utf8_lossy(&buffer[2..end]).into_owned();
                let numbers: Vec<u32> = body.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect();
                match (buffer[end], numbers.as_slice()) {
                    (kind @ (b'M' | b'm'), &[button, x, y]) if body.starts_with('<') => {
                        let (cw, ch) = self.cell();
                        let (x, y) = (x.saturating_sub(1) as f64, y.saturating_sub(1) as f64);
                        let (x, y) = if self.pixel_mouse { (x, y) } else { ((x + 0.5) * cw, (y + 0.5) * ch) };
                        self.mouse(button, x, y, kind == b'M');
                    }
                    (b'y', &[1016, state]) => {
                        self.pixel_mouse = state == 1 || state == 3;
                        log(format_args!("pixel mouse {state}"));
                    }
                    _ => {
                        let key = buffer[..=end].to_vec();
                        if !self.key(&key)? {
                            return Ok(false);
                        }
                    }
                }
                end + 1
            } else {
                let key = [buffer[0]];
                if !self.key(&key)? {
                    return Ok(false);
                }
                1
            };
            buffer.drain(..used);
        }
        Ok(true)
    }

    fn index_at(&self, x: f64) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        let from_last = ((layout.plot_w - self.camera.right - x) / self.camera.spacing).round();
        let at = self.candles.len() as f64 - 1.0 - from_last;
        (at >= 0.0 && at < self.candles.len() as f64).then_some(at as usize)
    }

    fn draw(&mut self) -> Result<(), Fail> {
        let (columns, rows) = self.chart_cells();
        let (cw, ch) = self.cell();
        let (width, height) = (columns * cw, rows * ch);
        let coarse = width * height > SHARP_LIMIT && self.moved.elapsed() < SETTLE && !self.snapshot;
        let scale = if coarse { 0.5 } else { 1.0 };
        let (w, h) = ((width * scale) as u32, (height * scale) as u32);
        if cw < 1.0 || width < 300.0 || height < 200.0 {
            return Ok(write("\x1b[H\x1b[2Kmake this pane bigger".as_bytes())?);
        }
        let started = Instant::now();
        let spare = self.map.take().filter(|map| (map.width(), map.height()) == (w, h));
        let Some(mut map) = spare.or_else(|| Pixmap::new(w, h)) else { return Ok(()) };
        self.times.retain(|t| t.elapsed() < Duration::from_secs(1));
        let status = if self.lost {
            "DISCONNECTED: these prices are old".to_string()
        } else if !self.notice.is_empty() {
            self.notice.clone()
        } else if self.candles.is_empty() {
            "loading".into()
        } else {
            format!(
                "{} fps   draw {:.0} ms   pack {:.0} ms   round trip {:.0} ms   {} KB{}",
                self.times.len(), self.draw_ms, self.pack_ms, self.trip_ms, self.kilobytes, if self.pixel_mouse { "" } else { "   cell mouse" }
            )
        };
        if std::mem::take(&mut self.studies_old) {
            self.studies = studies::compute(&self.candles, &self.indicators, self.step());
        }
        let title = format!("{} · {} · Hyperliquid", self.market, self.interval);
        let scene = Scene {
            title: &title,
            candles: &self.candles,
            studies: &self.studies,
            levels: &self.levels,
            step_ms: self.step(),
            decimals: self.decimals,
            status: &status,
        };
        let ratio = self.ratio();
        let layout = chart::draw(&mut map, &mut self.fonts, &self.camera.scaled(scale), &scene, ratio * scale);
        // Kept without the numbers, to put different numbers on later.
        self.behind.clear();
        for readout in chart::readouts(&layout, &scene, self.hovered, ratio * scale) {
            self.behind.extend(chart::crop(&map, readout.x, readout.y, readout.w, readout.h));
            readout.draw(&mut map, &mut self.fonts, readout.x, readout.y.floor(), ratio * scale);
        }
        self.readouts_dirty = false;
        self.layout = Some(layout.scaled(1.0 / scale));
        self.draw_ms = started.elapsed().as_secs_f64() * 1e3;

        if std::mem::take(&mut self.snapshot) {
            map.save_png("/tmp/pixel-chart.png")?;
        }
        let (id, old) = (FRAMES[self.frame % 2], FRAMES[(self.frame + 1) % 2]);
        self.frame += 1;
        let mut out = b"\x1b[?2026h\x1b[2;1H".to_vec();
        // The new frame goes over the old one, which then goes away.
        upload(&mut out, id, &map, false, &format!("c={columns},r={rows},z={}", self.frame % 1000), true);
        for n in 0..self.behind.len() as u32 {
            write!(out, "\x1b_Ga=d,d=I,i={},q=2\x1b\\", READOUTS + n)?;
        }
        write!(out, "\x1b_Ga=d,d=I,i={old},q=2\x1b\\\x1b[?2026l")?;
        self.kilobytes = out.len() / 1024;
        self.pack_ms = started.elapsed().as_secs_f64() * 1e3 - self.draw_ms;
        self.map = Some(map);
        self.coarse = coarse;
        self.waiting = Some(Instant::now());
        self.times.push(Instant::now());
        write(&out)?;
        (self.dirty, self.ticked, self.drawn) = (false, false, Instant::now());
        self.cross_dirty = true;
        Ok(())
    }

    /// Puts new numbers on the chart without redrawing it.
    fn update_readouts(&mut self, out: &mut Vec<u8>) {
        let Some(layout) = &self.layout else { return };
        let ratio = self.ratio();
        let scene = Scene {
            title: "",
            candles: &self.candles,
            studies: &self.studies,
            levels: &[],
            step_ms: 0,
            decimals: self.decimals,
            status: "",
        };
        let readouts: Vec<Readout> = chart::readouts(layout, &scene, self.hovered, ratio);
        let (cw, ch) = self.cell();
        for (n, (readout, behind)) in readouts.iter().zip(&self.behind).enumerate() {
            let mut map = behind.clone();
            readout.draw(&mut map, &mut self.fonts, 0.0, 0.0, ratio);
            let (column, row) = ((readout.x / cw) as u32, (readout.y / ch) as u32);
            let (dx, dy) = ((readout.x - column as f64 * cw) as u32, (readout.y - row as f64 * ch) as u32);
            out.extend_from_slice(format!("\x1b[{};{}H", row + 2, column + 1).as_bytes());
            upload(out, READOUTS + n as u32, &map, false, &format!("X={dx},Y={dy},z=1500"), false);
        }
    }

    /// The crosshair is separate images, so moving it never redraws the chart.
    fn crosshair(&mut self) -> Result<(), Fail> {
        self.cross_dirty = false;
        let started = Instant::now();
        let ratio = self.ratio();
        let (cw, ch) = self.cell();
        let mut out = b"\x1b[?2026h".to_vec();
        // A coarse frame is about to be replaced, numbers and all.
        if std::mem::take(&mut self.readouts_dirty) && !self.coarse {
            self.update_readouts(&mut out);
        }
        let Some(layout) = &self.layout else { return Ok(()) };
        if !self.cross_ready {
            let mut lines = [(CROSS_V, ratio, layout.axis_y), (CROSS_H, layout.plot_w, ratio)].into_iter();
            for (id, w, h) in &mut lines {
                let Some(mut map) = Pixmap::new(w as u32, h as u32) else { return Ok(()) };
                let long = 5.0 * ratio;
                let width = map.width() as usize;
                for (i, p) in map.data_mut().chunks_exact_mut(4).enumerate() {
                    let along = if id == CROSS_V { i / width } else { i % width };
                    if (along as f64 / long) as usize % 2 == 0 {
                        p.copy_from_slice(&[149, 152, 161, 255]);
                    }
                }
                // Uploaded without showing it yet.
                let mut bytes = vec![];
                upload(&mut bytes, id, &map, true, "z=2000", false);
                let text = String::from_utf8(bytes)?.replacen("a=T,", "a=t,", 1).replacen("p=1,", "", 1);
                out.extend_from_slice(text.as_bytes());
            }
            self.cross_ready = true;
        }
        let inside = self.mouse.filter(|(x, y)| *x < layout.plot_w && *y >= 0.0 && *y < layout.axis_y);
        let place = |x: f64, y: f64| {
            let (x, y) = (x.max(0.0), y.max(0.0));
            let (column, row) = ((x / cw) as u32, (y / ch) as u32);
            (format!("\x1b[{};{}H", row + 2, column + 1), (x - column as f64 * cw) as u32, (y - row as f64 * ch) as u32)
        };
        if let Some((x, y)) = inside {
            let (width, height) = (layout.w, layout.h);
            let (plot_w, axis_y, price) = (layout.plot_w, layout.axis_y, layout.price(y));
            let on_candles = y < layout.plot_h;
            let at = self.index_at(x);
            // Snaps to a candle, like the original.
            let snapped = at.map_or(x, |i| {
                plot_w - self.camera.right - (self.candles.len() - 1 - i) as f64 * self.camera.spacing
            });
            let snapped = snapped.round().clamp(0.0, plot_w - ratio);
            if !on_candles {
                for id in [CROSS_H, TAG_PRICE] {
                    write!(out, "\x1b_Ga=d,d=i,i={id},q=2\x1b\\")?;
                }
            }
            let lines = if on_candles { 2 } else { 1 };
            for (id, x, y) in [(CROSS_V, snapped - (ratio / 2.0).floor(), 0.0), (CROSS_H, 0.0, y)].into_iter().take(lines) {
                let (cursor, dx, dy) = place(x, y);
                write!(out, "{cursor}\x1b_Ga=p,i={id},p=1,X={dx},Y={dy},z=2000,C=1,q=2\x1b\\")?;
            }
            if on_candles {
            let tag = chart::label(&mut self.fonts, &chart::number(price, self.decimals), width - plot_w, ratio);
            let (cursor, dx, dy) = place(plot_w, (y - 10.0 * ratio).clamp(0.0, axis_y - 20.0 * ratio));
            out.extend_from_slice(cursor.as_bytes());
            upload(&mut out, TAG_PRICE, &tag, false, &format!("X={dx},Y={dy},z=2001"), false);
            }
            if let Some(at) = at {
                let w = 150.0 * ratio;
                let tag = chart::label(&mut self.fonts, &chart::moment(self.candles[at].t), w, ratio);
                let (cursor, dx, dy) = place((snapped - w / 2.0).clamp(0.0, plot_w - w), (axis_y + 4.0 * ratio).min(height - 20.0 * ratio));
                out.extend_from_slice(cursor.as_bytes());
                upload(&mut out, TAG_TIME, &tag, false, &format!("X={dx},Y={dy},z=2001"), false);
            }
        } else {
            for id in [CROSS_V, CROSS_H, TAG_PRICE, TAG_TIME] {
                write!(out, "\x1b_Ga=d,d=i,i={id},q=2\x1b\\")?;
            }
        }
        out.extend_from_slice(b"\x1b[?2026l");
        write(&out)?;
        log(format_args!("cross {:.2} waited {:.1}", started.elapsed().as_secs_f64() * 1e3, self.pointed.elapsed().as_secs_f64() * 1e3));
        Ok(())
    }

    fn run(&mut self, events: Receiver<Event>) -> Result<(), Fail> {
        let mut buffer = vec![];
        let began = Instant::now();
        loop {
            // Take everything that has arrived, then draw once.
            let mut next = events.recv_timeout(Duration::from_millis(if self.dirty || self.coarse || self.demo.is_some() { 4 } else { 100 }));
            loop {
                match next {
                    Ok(Event::Input(bytes)) => {
                        buffer.extend(bytes);
                        if !self.input(&mut buffer)? {
                            return Ok(());
                        }
                    }
                    Ok(Event::Data(message)) => self.data(message),
                    Ok(Event::Lost) => (self.lost, self.dirty) = (true, true),
                    Ok(Event::Closed) => return Ok(()),
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(RecvTimeoutError::Timeout) => break,
                }
                next = events.try_recv().map_err(|_| RecvTimeoutError::Timeout);
            }
            let size = window();
            if size != self.size {
                self.size = size;
                self.cross_ready = false;
                (self.mouse, self.hovered) = (None, None);
                self.text_drawn -= Duration::from_secs(2);
                write(b"\x1b_Ga=d,d=A,q=2\x1b\\\x1b[2J")?;
                self.dirty = true;
            }
            if self.size.2 == 0 {
                return Err("the terminal doesn't report its size in pixels".into());
            }
            if !self.answered && began.elapsed() > Duration::from_secs(5) && self.frame > 0 {
                return Err("the terminal never confirmed an image, so it probably can't show them".into());
            }
            // One frame in flight, so a slow terminal drops frames, not time.
            let busy = self.waiting.is_some_and(|sent| sent.elapsed() < Duration::from_millis(500));
            let over = self.mouse.and_then(|(x, _)| self.index_at(x));
            if over != self.hovered {
                (self.hovered, self.readouts_dirty, self.cross_dirty) = (over, true, true);
            }
            // A frame this big takes long enough to make the pointer stutter.
            let large = self.layout.as_ref().is_some_and(|l| l.w * l.h > SHARP_LIMIT);
            let pointing = large && self.pointed.elapsed() < Duration::from_millis(150);
            if self.ticked && self.drawn.elapsed() > Duration::from_millis(if pointing { 1000 } else { 250 }) {
                self.dirty = true;
            }
            if self.cross_dirty && self.layout.is_some() {
                self.crosshair()?;
            }
            // Steady enough to read, and the countdown keeps moving.
            let since = self.text_drawn.elapsed();
            if since > Duration::from_millis(if self.text_dirty { 100 } else { 1000 }) {
                self.draw_text()?;
            }
            if self.coarse && self.moved.elapsed() >= SETTLE {
                self.dirty = true;
            }
            if let Some(since) = self.demo
                && !busy
            {
                let seconds = since.elapsed().as_secs_f64();
                if seconds < 5.0 {
                    self.pan(if (seconds as u64).is_multiple_of(2) { 14.0 } else { -14.0 });
                } else {
                    self.demo = None;
                }
            }
            if self.dirty && !busy {
                self.draw()?;
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn main() -> Result<(), Fail> {
    let view = std::env::args().nth(1).unwrap_or_else(|| "btc".into());
    let home = std::env::var("OPENTRADE_HOME").or_else(|_| std::env::var("HOME").map(|home| home + "/.opentrade"))?;
    let mut socket = UnixStream::connect(home + "/opentraded.sock").map_err(|e| format!("is the daemon running? {e}"))?;
    writeln!(socket, "{}", json!({"op": "attach"}))?;
    writeln!(socket, "{}", json!({"op": "open", "views": [view]}))?;
    let fonts = Fonts::load().ok_or("no usable font found")?;

    let (tx, events) = channel();
    let (reader, lines) = (tx.clone(), BufReader::new(socket.try_clone()?));
    std::thread::spawn(move || {
        for line in lines.lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str(&line)
                && reader.send(Event::Data(value)).is_err()
            {
                return;
            }
        }
        let _ = reader.send(Event::Lost);
    });

    let terminal = Terminal::enter()?;
    std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(n @ 1..) = std::io::stdin().read(&mut bytes) {
            if tx.send(Event::Input(bytes[..n].to_vec())).is_err() {
                return;
            }
        }
        let _ = tx.send(Event::Closed);
    });
    let mut app = App {
        view, socket, fonts,
        camera: Camera { spacing: 16.0, right: 120.0, stretch: 1.0, shift: 0.0, auto: true },
        candles: vec![], market: String::new(), interval: String::new(), indicators: vec![], levels: vec![],
        decimals: 0, data: Value::Null, book: Value::Null, grouping: 1, trades: vec![], text_dirty: true, snapshot: false,
        studies: Default::default(), studies_old: true, ticked: false, drawn: Instant::now(), pointed: Instant::now(),
        hovered: None, behind: vec![], readouts_dirty: false, map: None, moved: Instant::now(), coarse: false, pack_ms: 0.0, demo: None,
        text_drawn: Instant::now(), notice: String::new(), lost: false, size: window(), pixel_mouse: false, layout: None,
        mouse: None, drag: None, pressed: None, dirty: true, cross_dirty: false, cross_ready: false, frame: 0,
        waiting: None, asked_from: i64::MAX, times: vec![], draw_ms: 0.0, trip_ms: 0.0, kilobytes: 0, answered: false,
    };
    let result = app.run(events);
    drop(terminal);
    result
}
