#!/usr/bin/env bash
# Installs OpenTrade, connects it to Rex and opens the panes.
# Run it from a Rex pane on your Mac; elsewhere it installs just the command. It is safe to run again, e.g. after an update.
# Written for the bash 3.2 that macOS ships.
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: ./setup-terminal.sh [option]

Installs OpenTrade with a pretend-money account and a BTC chart, and opens
them in Rex. In any other terminal it installs just the command, since the
panes need Rex. Safe to run again.

  --check        say what is ready and what is missing, and change nothing
  --cli-only     install just the command, even in Rex
  --from-source  build with Rust, even if there is a download for this computer
  --uninstall    take out the program and the Rex plugin; keeps your accounts
                 and views in ~/.opentrade
  --help         show this
EOF
}

mode=install cli_only='' from_source=''
for argument in "$@"; do
  case "$argument" in
    --check) mode=check ;;
    --uninstall) mode=uninstall ;;
    --cli-only) cli_only=1 ;;
    --from-source) from_source=1 ;;
    -h | --help) usage; exit ;;
    *) usage >&2; exit 2 ;;
  esac
done

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
config="$HOME/.config/rex"
link="$config/opentrade"
init="$config/init.lua"
# The panes look for it here.
opentrade="$HOME/.cargo/bin/opentrade"
plugin='rex.plugin{ name = "opentrade", module = "opentrade.blocks" }'
version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -1)"
downloads="${OPENTRADE_DOWNLOADS:-https://github.com/saltyskip/trade-term-demo/releases/download/v$version}"
case ":$PATH:" in *":$HOME/.cargo/bin:"*) on_path=1 ;; *) on_path='' ;; esac
export PATH="$PATH:$HOME/.cargo/bin"

scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
log="$scratch/log"

# Output --------------------------------------------------------------------------

# Plain text when a program, such as an agent, is reading.
bold='' dim='' red='' green='' yellow='' reset='' live=''
if [ -t 1 ] && [ "${TERM:-dumb}" != dumb ]; then
  live=1
  if [ -z "${NO_COLOR:-}" ]; then
    bold=$'\033[1m' dim=$'\033[2m' red=$'\033[31m' green=$'\033[32m' yellow=$'\033[33m' reset=$'\033[0m'
  fi
fi

ok() { printf '  %s✓%s %s\n' "$green" "$reset" "$*"; }
note() { printf '  %s!%s %s\n' "$yellow" "$reset" "$*"; }
bad() { printf '  %s✗%s %s\n' "$red" "$reset" "$*"; }
die() {
  printf '\n%serror:%s %s\n' "$red$bold" "$reset" "$1" >&2
  shift
  for line in "$@"; do printf '  %s\n' "$line" >&2; done
  exit 1
}

# Runs a command quietly, and shows what it printed only if it fails.
quietly() {
  local doing="$1" started=$SECONDS status=0 pid
  shift
  if [ -z "$live" ]; then
    printf '  - %s...\n' "$doing"
    "$@" >"$log" 2>&1 </dev/null || status=$?
  else
    "$@" >"$log" 2>&1 </dev/null &
    pid=$!
    while kill -0 "$pid" 2>/dev/null; do
      printf '\r  %s-%s %s... %s%ss%s' "$dim" "$reset" "$doing" "$dim" $((SECONDS - started)) "$reset"
      sleep 0.2
    done
    wait "$pid" || status=$?
    printf '\r\033[K'
  fi
  if [ "$status" != 0 ]; then
    tail -40 "$log" >&2
    return "$status"
  fi
}

# Checks --------------------------------------------------------------------------

first_version() { grep -Eo '[0-9]+\.[0-9]+[^ ]*' | head -1 || true; }
# Panes need Rex 1.1.
supported() { [[ "$1" =~ ^([0-9]+)\.([0-9]+) ]] && ((BASH_REMATCH[1] > 1 || (BASH_REMATCH[1] == 1 && BASH_REMATCH[2] >= 1))); }

# Every copy of Rex on this Mac, to tell an old one on the PATH from an app that has no 1.1 inside.
list_copies() {
  while IFS= read -r app; do
    echo "app $(defaults read "$app/Contents/Info" CFBundleShortVersionString 2>/dev/null || echo unknown)  $app"
  done < <(find "${APPS:-/Applications}" "$HOME/Applications" -maxdepth 1 -iname 'rex*.app' 2>/dev/null)
  {
    type -ap rex
    find "${APPS:-/Applications}" "$HOME/Applications" -path '*/[Rr]ex*.app/*' -name rex -type f -perm -u+x 2>/dev/null || true
  } | sort -u | while IFS= read -r copy; do
    echo "command $("$copy" version 2>/dev/null </dev/null | first_version)  $copy$([ -L "$copy" ] && echo " -> $(readlink "$copy")" || true)"
  done
}

# Each check sets `problem` to what is wrong and `fix` to what to do about it.
problem='' fix=''

check_rex() {
  problem='' fix=''
  # The server draws the panes, and can be older than the command until it restarts.
  rex_version="$(rex version 2>/dev/null | first_version)"
  server_version="$(rex server status 2>/dev/null | grep -i '^version' | first_version || true)"
  if ! supported "$rex_version"; then
    problem="the panes need Rex Server 1.1, and this is ${rex_version:-unknown}"
    fix="Pick the Preview channel in Rex's settings, then Check for Updates (that app calls itself 1.0.2-preview), then run this again."
    local kind found
    while read -r kind found _; do
      if [ "$kind" = command ] && supported "$found"; then
        problem="your Rex app contains $found, but its server is still $rex_version"
        fix="Save your work, because this ends every running program. Then update the server in Rex under Settings > Server, and run this again in a new pane."
      fi
    done < <(list_copies)
    return 1
  elif [ -n "$server_version" ] && ! supported "$server_version"; then
    problem="Rex is updated, but its old server ($server_version) is still running"
    fix="Save your work, because this ends every running program. Then restart it in Rex under Settings > Server, and run this again."
    return 1
  fi
}

check_link() {
  problem='' fix=''
  if [ -L "$link" ]; then
    [ "$(readlink "$link")" = "$repo/rex" ] && return
    problem="$link already points to $(readlink "$link")"
    fix="Remove it, then run this again."
    return 1
  elif [ -e "$link" ]; then
    problem="$link exists and is not a link"
    fix="Move it away, then run this again."
    return 1
  fi
}

has_plugin() { [ -f "$init" ] && grep -Eq '^[^-]*opentrade\.blocks' "$init"; }
running() { [ -x "$opentrade" ] && "$opentrade" status >/dev/null 2>&1; }

# The release file for this computer, or nothing if there is none.
asset() {
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) echo opentrade-macos-arm64.tar.gz ;;
    Linux-x86_64) echo opentrade-linux-x64.tar.gz ;;
    Linux-aarch64 | Linux-arm64) echo opentrade-linux-arm64.tar.gz ;;
  esac
}

# Whether this folder has program changes that the release of the same version lacks.
changed_since_release() {
  git -C "$repo" rev-parse -q --verify "v$version^{commit}" >/dev/null 2>&1 &&
    ! git -C "$repo" diff --quiet "v$version" -- src Cargo.toml Cargo.lock 2>/dev/null
}

can_download() {
  [ -z "$from_source" ] && [ -n "$(asset)" ] && ! changed_since_release &&
    curl -fsSL --connect-timeout 10 --max-time 30 -o "$scratch/sums" "$downloads/SHA256SUMS" 2>/dev/null &&
    grep -q " $(asset)\$" "$scratch/sums"
}

# Changes -------------------------------------------------------------------------

sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }

download() {
  local file wanted
  file="$(asset)"
  curl -fsSL --connect-timeout 10 --max-time 300 -o "$scratch/$file" "$downloads/$file" || return
  wanted="$(grep " $file\$" "$scratch/sums" | cut -d' ' -f1)"
  if [ "$(sha256 "$scratch/$file")" != "$wanted" ]; then
    echo "the download does not match its checksum"
    return 1
  fi
  tar -xzf "$scratch/$file" -C "$scratch" opentrade || return
  # Shows that it runs here at all, before it replaces one that does.
  "$scratch/opentrade" --version || return
  mkdir -p "$(dirname "$opentrade")" || return
  # By renaming, since the old one may be running.
  cp "$scratch/opentrade" "$opentrade.new" && mv -f "$opentrade.new" "$opentrade"
}

build() { cargo install --locked --force --path "$repo" --root "$HOME/.cargo"; }

restart() {
  if running; then
    "$opentrade" stop
    for _ in $(seq 50); do
      running || break
      sleep 0.1
    done
  fi
  "$opentrade" start
}

# Takes our line out of the config: a Rex that can't read it reports the config as broken.
remove_line() {
  if [ -f "$init" ] && grep -Fxq "$plugin" "$init"; then
    local kept
    kept="$(grep -Fxv "$plugin" "$init" || true)"
    # Written through, in case the file is a link.
    printf '%s\n' "$kept" >"$init"
    rex config reload >/dev/null 2>&1 || true
    note "took the OpenTrade line back out of $init"
  fi
}

add_line() {
  local old=''
  mkdir -p "$config"
  [ -L "$link" ] || ln -s "$repo/rex" "$link"
  has_plugin && return
  if [ -f "$init" ]; then
    [ -e "$init.before-opentrade" ] || cp "$init" "$init.before-opentrade"
    old="$(cat "$init")"
    note "your old Rex config is saved as $init.before-opentrade"
  fi
  # First, because nothing may follow a final `return`.
  printf '%s\n%s\n' "$plugin" "$old" >"$init"
}

# A reload returns before the plugin has started and told Rex which panes it has.
wait_for_plugin() {
  for _ in $(seq 40); do
    if grep -q 'dev\.opentrade\.account' <<<"$(rex block types 2>&1)"; then return; fi
    sleep 0.5
  done
  rex block types 2>&1 || true
  rex server status 2>&1 || true
  return 1
}

open_panes() {
  rex block new dev.opentrade.view '{"view":"btc"}' && rex block new dev.opentrade.account '{"account":"hl"}'
}

# The three things this can do -----------------------------------------------------

no_rex=''
if [ "$mode" != uninstall ] && [ -z "$cli_only" ] && ! command -v rex >/dev/null; then
  no_rex=1 cli_only=1
fi
warn_no_rex() {
  note "Rex was not found, so this is just the opentrade command, without the chart panes."
  echo "    For those, run this again in the Rex terminal: https://www.superlogical.com/rex"
}

if [ "$mode" = check ]; then
  printf '\n%sOpenTrade %s%s: what is ready\n\n' "$bold" "$version" "$reset"
  missing=''
  [ -z "$no_rex" ] || warn_no_rex
  if [ -z "$cli_only" ]; then
    if check_rex; then ok "Rex $rex_version"; else bad "$problem"; echo "    $fix"; missing=1; fi
    if ! check_link; then bad "$problem"; echo "    $fix"; missing=1; fi
  fi
  if can_download; then
    ok "there is a download for this computer, so Rust is not needed"
  elif command -v cargo >/dev/null; then
    ok "Rust is here to build it with (no matching download, or --from-source)"
  else
    bad "there is no download for this version and computer, and Rust is not installed"
    echo "    Get Rust from https://rustup.rs"
    missing=1
  fi
  if [ -x "$opentrade" ]; then ok "installed: $("$opentrade" --version)"; else note "not installed yet"; fi
  if running; then ok "the daemon is running"; else note "the daemon is not running"; fi
  if [ -z "$cli_only" ]; then
    if has_plugin; then ok "the plugin is in $init"; else note "setup will add one line to $init, and keep a copy of the old file"; fi
  fi
  if [ -n "$missing" ]; then
    printf '\nFix the lines marked ✗, then run this again.\n'
    exit 1
  fi
  printf '\nNothing is in the way. Run the same command without --check to set it up.\n'
  exit
fi

if [ "$mode" = uninstall ]; then
  printf '\n%sRemoving OpenTrade%s\n\n' "$bold" "$reset"
  if running; then "$opentrade" stop >/dev/null; ok "stopped the daemon"; fi
  remove_line
  if has_plugin; then note "$init still mentions opentrade.blocks; take that out yourself"; fi
  if [ -L "$link" ] && [ "$(readlink "$link")" = "$repo/rex" ]; then rm "$link"; ok "removed $link"; fi
  if [ -e "$opentrade" ]; then
    # Cargo keeps a list of what it installed.
    cargo uninstall --root "$HOME/.cargo" opentrade >/dev/null 2>&1 || true
    rm -f "$opentrade"
    ok "removed $opentrade"
  fi
  printf '\nYour accounts and views are still in ~/.opentrade. Stored API keys are too, or in the\nKeychain on a Mac; to forget those, run "opentrade account rm NAME" before uninstalling.\n'
  exit
fi

printf '\n%sSetting up OpenTrade %s%s\n\n' "$bold" "$version" "$reset"

# Everything that could be missing or in the way, before anything is changed.
[ -z "$no_rex" ] || warn_no_rex
if [ -z "$cli_only" ]; then
  if ! check_rex; then
    remove_line
    copies="$(list_copies)"
    [ -z "$copies" ] || printf '\nCopies of Rex on this Mac:\n%s\n' "$copies"
    die "$problem" "$fix"
  fi
  check_link || die "$problem" "$fix"
  ok "Rex $rex_version"
fi

if can_download; then
  quietly "Downloading opentrade" download || die "the download did not work" "Run this again, or build it with --from-source."
else
  command -v cargo >/dev/null ||
    die "there is no download for this version and computer, and Rust is needed to build it" "Get it from https://rustup.rs, then run this again."
  quietly "Building opentrade, which takes a few minutes the first time" build || die "the build failed; the lines above say why"
fi
ok "Installed $("$opentrade" --version)"

quietly "Starting the daemon" restart || die "the daemon did not start; the lines above say why"
ok "Daemon running"

# An account of that name may be the user's own, and hold real money.
hl="$("$opentrade" --json account list | tr '{' '\n' | grep '"name":"hl"' || true)"
paper=1
if [ -n "$hl" ]; then
  ok "Kept your account hl"
  if ! grep -q '"mode":"paper"' <<<"$hl"; then
    paper=''
    note "hl is not a paper account: orders on it go to the exchange"
  fi
else
  quietly "Adding an account" "$opentrade" account add hl --venue hyperliquid || die "could not add the paper account"
  ok "Paper account hl, with pretend money"
fi
if grep -q '"id":"btc"' <<<"$("$opentrade" --json view list)"; then
  ok "Kept your view btc"
else
  quietly "Adding a chart" "$opentrade" view new btc --market BTC --interval 5m || die "could not add the BTC chart"
  ok "BTC chart"
fi

if [ -n "$cli_only" ]; then
  printf '\n%sDone.%s Try:\n\n  opentrade quote BTC\n  opentrade buy BTC --usd 50 --preview\n  opentrade --help\n' "$bold" "$reset"
  # shellcheck disable=SC2016  # for the user to paste
  [ -n "$on_path" ] || printf '\nFirst add it to your PATH:  export PATH="$HOME/.cargo/bin:$PATH"\n'
  # Again, because a build can scroll the first one away.
  if [ -n "$no_rex" ]; then echo; warn_no_rex; fi
  exit
fi

add_line
if ! quietly "Loading the plugin" rex config reload; then
  remove_line
  die "Rex $rex_version could not load the OpenTrade plugin"
fi
quietly "Waiting for Rex to start the plugin" wait_for_plugin || die "Rex did not start the OpenTrade plugin within 20 seconds; the lines above should say why"
ok "Rex plugin"
quietly "Opening the panes" open_panes || die "Rex $rex_version could not open a pane" "The panes were written for 1.1.0-preview.3."
ok "Panes open"

printf '\n%sDone.%s In the chart, press:\n\n  h  all keys\n  b  buy\n  s  sell\n' "$bold" "$reset"
[ -z "$paper" ] || printf '\nThe account hl uses pretend money and is not connected to an exchange.\n'
