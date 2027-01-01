# OpenTrade (demo)

Live market charts, order books and news in terminal panes, which you and your
agents can both read and change. This is a proof of concept: expect rough edges.

A local financial runtime. One daemon owns the venue connections and state;
the CLI, agents and Rex blocks are all clients of it.

## Set it up

On a Mac with [Rex](https://www.superlogical.com/rex) (Server 1.1, which is in its
Preview channel for now), clone this repo, open Claude Code or another coding
agent in the folder from a Rex pane, and say:

> Set up OpenTrade for me.

Or do it yourself, also from a Rex pane:

    ./setup-terminal.sh

Either way you get a live BTC chart and an account with pretend money. Add
`--check` to see what it needs without changing anything, or `--uninstall` to undo
it. It downloads the program if there is a release for this version, and otherwise
builds it, which needs [Rust](https://rustup.rs).

The panes only work in Rex. In any other terminal, the script says so and installs
just the command.

### Just the command

The command works without Rex. There are downloads for Apple Silicon Macs, Linux
and Windows; Intel Macs have to build it.

Mac and Linux, where `--cli-only` is only needed inside Rex:

    ./setup-terminal.sh --cli-only

Windows: get `opentrade-windows-x64.zip` from the
[releases](https://github.com/saltyskip/trade-term-demo/releases), unpack it, and in
that folder run `.\opentrade start`. Or build it with
`cargo install --locked --path .`

    opentrade quote BTC
    opentrade watch BTC --json     # one JSON object per line, for scripts and agents
    opentrade candles BTC --interval 1h
    opentrade trades BTC
    opentrade spread BTC           # one asset across exchanges
    opentrade status               # feeds, and how many clients share each

`BTC` is a Hyperliquid perpetual. `binance:BTC-USDT` and `coinbase:BTC-USD` are spot
markets.

## Accounts and orders

    opentrade account add hl --venue hyperliquid    # paper: pretend money, no key
    opentrade buy BTC --usd 50                      # shows the order and asks first
    opentrade balances
    opentrade close BTC

Accounts are `paper` unless you pass `--mode test`, for an exchange's test system,
or `--mode live`, for **real money**. One order is at most $100 and a day's orders
$500, unless you set other limits when you add the account. Live keys that can
move funds off the exchange are refused.

API keys are kept in the Keychain on a Mac. On Linux and Windows they are in a file
that is not encrypted, in `~/.opentrade/keys`, closed to other users.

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

`setup-terminal.sh` does this for you. By hand, link this repo's `rex` folder into the
Rex config folder:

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

Or run `./setup-terminal.sh --pixel-chart`, which needs Rust. It installs
`~/.cargo/bin/pixel-chart`, and in Rex it opens in place of the text chart.
`--uninstall` removes it too.

Drag to pan, scroll to zoom, drag an axis to stretch it, `[ ]` for the interval,
`g` for the book's price step, `0` for live, `q` to quit. Its candle geometry
follows TradingView's [Lightweight Charts](https://github.com/tradingview/lightweight-charts)
(Apache-2.0).

## Layout

- `src/model.rs`: venue-neutral types
- `src/protocol.rs`: newline-delimited JSON over `~/.opentrade/opentraded.sock`, or a
  named pipe on Windows
- `src/platform.rs`: what differs between macOS, Linux and Windows
- `src/venues.rs`: which venue a market belongs to
- `src/hyperliquid.rs`: the Hyperliquid connection and its shared feeds
- `src/cex.rs`, `src/binance.rs`, `src/coinbase.rs`: the same for spot exchanges
- `src/trading.rs`, `src/hyperliquid_orders.rs`: accounts, limits and orders
- `src/vault.rs`: where API keys are kept
- `src/news.rs`: headlines from public feeds
- `src/views.rs`: views, saved in `~/.opentrade/views.json`
- `src/daemon.rs`, `src/main.rs`: the daemon and the CLI
- `rex/blocks.lua`: the pane, which only draws what `opentrade attach` sends
- `rex/trollbox.lua`: the mock trollbox
