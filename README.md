# OpenTrade (demo)

Live market charts, order books and news in terminal panes, which you and your
agents can both read and change. This is a proof of concept: expect rough edges.

A local financial runtime. One daemon owns the venue connections and state;
the CLI, agents and Rex blocks are all clients of it.

You need a recent stable [Rust](https://rustup.rs). It has only been tried on
macOS. The CLI works on its own; the panes need [Rex](https://www.superlogical.com/rex).

    cargo install --path .
    opentrade start                # background daemon
    opentrade quote BTC
    opentrade watch BTC --json     # one JSON object per line, for scripts and agents
    opentrade candles BTC --interval 1h
    opentrade trades BTC
    opentrade status               # feeds, and how many clients share each

Today it streams public Hyperliquid perpetuals data. There are no accounts,
keys or orders yet.

## Views

A view is a saved description of what you are looking at: kind, markets,
interval and indicators. The daemon owns views, so any client can change one and
every pane showing it follows. Views never hold layout, size or colors.

    opentrade view new eth --market ETH --interval 5m --indicators ema:20,ema:50
    opentrade view new watch --kind watchlist --market BTC,ETH,SOL
    opentrade view set eth --interval 1h
    opentrade view set eth --compare BTC --indicators bb:20,vwap,vp,rsi:14,macd
    opentrade view level eth 1450 --label support
    opentrade view list

Press `h` in a pane for its keys.

Kinds are `candles`, `market`, `depth`, `watchlist` and `news`. News comes from
public feeds (crypto publishers, Yahoo Finance, Google News), and lags by minutes
or more. `enter` previews a story in Quick Look, `o` opens it in the browser.

A client that displays views runs `opentrade attach`, one process for all of them.

## Rex block

Link this repo's `rex` folder into the Rex config folder:

    ln -s "$PWD/rex" ~/.config/rex/opentrade

Add this to `~/.config/rex/init.lua`, then run `rex config reload`:

    rex.plugin{ name = "opentrade", module = "opentrade.blocks" }

Then open a view in a pane, or leave out the options to pick one from a list:

    rex block new dev.opentrade.view '{"view":"eth"}'

There is also a mock trollbox. The people in it are scripted and nothing is sent
anywhere; only the BTC price is real, and it needs a BTC view open:

    rex block new dev.opentrade.trollbox

Rex's Lua block API is experimental and undocumented; this was written against
1.1.0-preview.3.

## Pixel chart

`experiments/pixel-chart` is the chart as a small terminal program: candles drawn
as real pixels, with drag, scroll to zoom and a crosshair, and the order book and
trades as text beside it. It shows a view from the daemon, so it follows the same
changes. It needs a terminal with the Kitty graphics protocol and has only been
tried in Rex.

    cd experiments/pixel-chart
    cargo run --release -- eth

Drag to pan, scroll to zoom, drag an axis to stretch it, `[ ]` for the interval,
`g` for the book's price step, `0` for live, `q` to quit. Its candle geometry
follows TradingView's [Lightweight Charts](https://github.com/tradingview/lightweight-charts)
(Apache-2.0).

## Layout

- `src/model.rs`: venue-neutral types
- `src/protocol.rs`: newline-delimited JSON over `~/.opentrade/opentraded.sock`
- `src/hyperliquid.rs`: the venue connection and its shared feeds
- `src/news.rs`: headlines from public feeds
- `src/views.rs`: views, saved in `~/.opentrade/views.json`
- `src/daemon.rs`, `src/main.rs`: the daemon and the CLI
- `rex/blocks.lua`: the pane, which only draws what `opentrade attach` sends
- `rex/trollbox.lua`: the mock trollbox
