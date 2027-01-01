# OpenTrade

A local trading runtime: one daemon owns the exchange connections, accounts and
saved views; the `opentrade` command and the Rex panes are its clients. See
`README.md` for what it does and where things are.

## Setting it up for someone

When asked to install or set up OpenTrade:

1. Run `./setup-terminal.sh --check`. It changes nothing and says what is missing.
2. If something is missing, pass on the fix it prints. Restarting the Rex server
   ends every running program, maybe including you, so leave that to the user.
3. Say what setup will change. In Rex, it installs `~/.cargo/bin/opentrade`, starts a
   background daemon, adds a pretend-money account and a BTC chart, and adds one
   line to `~/.config/rex/init.lua` after saving a copy.
4. Run `./setup-terminal.sh`. If it has to build, allow ten minutes.
5. Check with `~/.cargo/bin/opentrade quote BTC`, then tell them `h` in the chart
   lists its keys.

The panes only work in the Rex terminal. Anywhere else, setup warns about that and
installs just the command; pass the warning on. On Windows, follow the README.
`./setup-terminal.sh --uninstall` undoes the setup.

## Money and keys

- Use paper accounts unless the user asks for another kind.
- Never place, close or cancel an order on a `live` account unless the user asked
  for that very order. Show them `--preview` first, and never add `--yes` on your
  own. `opentrade account list` shows each account's mode.
- Never ask for an API key in chat, and never read, print or store one. The user
  runs `opentrade account add` in their own terminal, and it asks them there.
- Don't raise an account's limits to get an order through.

## Working on the code

- `cargo test` runs everything and needs no network. `tests/daemon.rs` runs the
  real daemon in a temporary folder.
- To try things by hand, set `OPENTRADE_HOME` to a temporary folder, so that the
  user's own daemon, accounts and views are left alone.
- Anything that differs between systems belongs in `src/platform.rs`. It has to
  build on macOS, Linux and Windows.
- Every order goes through `place` in `src/trading.rs`, where limits are enforced.
  Don't add a way around it.
- `setup-terminal.sh` must work in bash 3.2, which is what macOS has.

To release, set the version in `Cargo.toml`, run `cargo check` to update
`Cargo.lock`, and once that is merged, push a tag such as `v0.1.0`.
