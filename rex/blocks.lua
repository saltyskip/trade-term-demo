-- The OpenTrade block: a pane that shows one view from the local daemon.
--
-- The daemon owns the views (which markets, interval and indicators) and the
-- data. This file only draws them. Keys that change a view send the change to
-- the daemon, so every pane showing that view follows. Zoom, scrolling and the
-- crosshair belong to the pane alone.
local BIN = os.getenv("OPENTRADE_BIN") or (rex.fs.home_dir() .. "/.cargo/bin/opentrade")
local RETRY_SECS = 2
local HISTORY = 5000
local TRADES_KEPT = 300
local INTERVALS = { "1m", "5m", "15m", "1h", "4h", "1d" }

local floor, ceil, max, min = math.floor, math.ceil, math.max, math.min
local function round(n) return floor(n + 0.5) end

-- Style -----------------------------------------------------------------------

local style = rex.tui.style
local UP, DOWN = "#26a69a", "#ef5350"
local bold, dim = style{ bold = true }, style{ fg = "#7d8590" }
local up, down, warn = style{ fg = UP }, style{ fg = DOWN }, style{ fg = "#e3b341" }
local up_soft, down_soft = style{ fg = "#1b5e57" }, style{ fg = "#7f3230" }
local up_faint, down_faint = style{ fg = "#143f3b" }, style{ fg = "#4f2423" }
local up_tag, down_tag = style{ fg = "#ffffff", bg = "#1c7d74", bold = true }, style{ fg = "#ffffff", bg = "#b23c3a", bold = true }
local up_row, down_row = style{ fg = "#d5ece9", bg = "#143f3b" }, style{ fg = "#f3d9d8", bg = "#4f2423" }
local up_bold, down_bold = style{ fg = UP, bold = true }, style{ fg = DOWN, bold = true }
local up_row_bold, down_row_bold = style{ fg = "#ffffff", bg = "#1c6d65", bold = true }, style{ fg = "#ffffff", bg = "#8f3432", bold = true }
local profile_bar, profile_peak = style{ fg = "#1f2630" }, style{ fg = "#3a4454" }
local day_line, level_line = style{ fg = "#57606a" }, style{ fg = "#a371f7" }
local level_tag = style{ fg = "#ffffff", bg = "#6e40c9", bold = true }
local grid, cross = style{ fg = "#30363d" }, style{ fg = "#8b949e" }
local cross_tag = style{ fg = "#0d1117", bg = "#c9d1d9" }
local LINES = { style{ fg = "#f0b429" }, style{ fg = "#58a6ff" }, style{ fg = "#d2a8ff" }, style{ fg = "#ff9bce" } }
local COMPARE = { style{ fg = "#ffa657" }, style{ fg = "#79c0ff" }, style{ fg = "#e6edf3" }, style{ fg = "#ff7b72" } }
-- Things that lines may be drawn over.
local BEHIND = { [grid] = true, [profile_bar] = true, [profile_peak] = true, [day_line] = true, [up_soft] = true, [down_soft] = true }

local STATUS = {
  live           = { up, "● live" },
  connecting     = { warn, "○ connecting" },
  stale          = { warn, "▲ stale" },
  disconnected   = { down, "✕ disconnected" },
  unknown_market = { down, "✕ not listed" },
}

-- Numbers ---------------------------------------------------------------------

local function commas(text)
  local sign, int, rest = text:match("^(%-?)(%d+)(.*)$")
  if not int then return text end
  int = int:reverse():gsub("(%d%d%d)", "%1,"):reverse():gsub("^,", "")
  return sign .. int .. rest
end

local function fixed(n, decimals) return commas(string.format("%." .. decimals .. "f", n)) end
local function price(value) return type(value) == "string" and commas(value) or "–" end

local function compact(n)
  if not n then return "–" end
  for _, unit in ipairs{ { 1e9, "B" }, { 1e6, "M" }, { 1e3, "K" } } do
    if n >= unit[1] then return string.format(n / unit[1] >= 100 and "%.0f%s" or n / unit[1] >= 10 and "%.1f%s" or "%.2f%s", n / unit[1], unit[2]) end
  end
  if n > 0 and n < 0.01 then return string.format("%.5f", n) end
  return string.format(n < 10 and "%.3f" or "%.1f", n)
end

-- Five significant figures is what the venue quotes, so show about that many.
local function decimals_for(n)
  return n > 0 and max(0, min(8, 4 - floor(math.log10(n)))) or 2
end

-- Canvas ----------------------------------------------------------------------

-- A grid of characters. Later puts win; flush prints each row in runs of style.
local function canvas(width, height)
  local c = { width = width, height = height, chars = {}, styles = {} }
  for y = 1, height do c.chars[y], c.styles[y] = {}, {} end
  return c
end

local function put(c, x, y, char, paint)
  if x >= 1 and x <= c.width and y >= 1 and y <= c.height then
    c.chars[y][x], c.styles[y][x] = char, paint
  end
end

local function put_text(c, x, y, text, paint)
  local i = 0
  for char in text:gmatch("[%z\1-\127\194-\244][\128-\191]*") do
    put(c, x + i, y, char, paint)
    i = i + 1
  end
end

local function flush(c, frame)
  for y = 1, c.height do
    local chars, styles, spans, x = c.chars[y], c.styles[y], {}, 1
    while x <= c.width do
      local paint, run = styles[x], {}
      while x <= c.width and styles[x] == paint do
        run[#run + 1] = chars[x] or " "
        x = x + 1
      end
      local text = table.concat(run)
      spans[#spans + 1] = paint and paint(text) or text
    end
    frame:print(1, y, table.unpack(spans))
  end
end

-- Braille puts 2x4 dots in a cell. `ys[i]` is the dot row (0 at the top, may be
-- fractional) for dot column i; missing entries break the line. Lines are drawn
-- only over empty cells and background, so they pass behind candles.
local DOTS = { { 1, 2, 4, 64 }, { 8, 16, 32, 128 } }
local function braille_line(c, ys, columns, paint)
  local cells, previous = {}, nil
  for i = 1, columns do
    local y = ys[i]
    if y then
      y = max(0, min(c.height * 4 - 1, round(y)))
      local from, to = y, y
      -- Join steep moves with a vertical stroke.
      if previous and previous < y then from = previous + 1 elseif previous and previous > y then to = previous - 1 end
      for dot = from, to do
        local key = floor(dot / 4) * c.width + floor((i - 1) / 2)
        cells[key] = cells[key] or {}
        cells[key][DOTS[(i - 1) % 2 + 1][dot % 4 + 1]] = true
      end
    end
    previous = y
  end
  for key, dots in pairs(cells) do
    local x, y, bits = key % c.width + 1, floor(key / c.width) + 1, 0
    for bit in pairs(dots) do bits = bits + bit end
    local under = c.chars[y][x]
    if not under or BEHIND[c.styles[y][x]] then put(c, x, y, utf8.char(0x2800 + bits), paint) end
  end
end

local SIDEWAYS = { "▏", "▎", "▍", "▌", "▋", "▊", "▉", "█" }
local EIGHTHS = { "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█" }

-- Data ------------------------------------------------------------------------

local panes = {}     -- open panes, by block ID
local views = nil    -- by view ID, once the daemon has sent them
local markets = {}   -- latest snapshot, by market
local books = {}     -- grouped order books, by "MARKET grouping"
local news = {}      -- { articles, problem }, by market
local trades = {}    -- recent trades, oldest first, by market
-- Candles, by "MARKET interval": { list, version, interval, cache }. The version
-- goes up with every change, so work derived from the list can be kept.
local series = {}
local views_version, last_error = 0, nil -- how a method learns what became of its change
local connection, problem, notice, notice_until
local looks = {}     -- balances and open orders, by account
local replies = {}   -- answers to `ask`, by tag; false while waiting
local last_tag = 0
local supervising = false

local function series_key(market, interval) return market .. " " .. interval end
local function view_of(pane) return views and pane.state.view and views[pane.state.view] end

-- Rex calls wait, which the callback that receives data can't, so this is put off.
local function retitle(pane)
  local view = view_of(pane)
  local title = view and table.concat(view.markets, " ") .. " " .. (view.kind == "candles" and view.interval or view.kind)
  if title and pane.titled ~= title then
    pane.titled = title
    pane:after(0, function(p) p:set_title(title) end)
  end
end

local function redraw(market)
  for _, pane in pairs(panes) do
    local view = view_of(pane)
    if not market then
      pane:redraw()
    elseif view then
      for _, name in ipairs(view.markets) do
        if name == market then pane:redraw() break end
      end
    end
  end
end

local function merge_candles(message)
  local key = series_key(message.market, message.interval)
  local entry = series[key] or { list = {}, version = 0, interval = message.interval, cache = {} }
  series[key] = entry
  local list, batch = entry.list, {}
  for i, raw in ipairs(message.candles) do
    batch[i] = { t = raw.t, o = tonumber(raw.o), h = tonumber(raw.h), l = tonumber(raw.l), c = tonumber(raw.c), v = tonumber(raw.v) }
  end
  local merged, i, k = {}, 1, 1
  if #batch == 0 then return end
  if #list > 0 and batch[1].t >= list[#list].t then
    -- The usual case: the newest candle changed, or a new one began.
    if batch[1].t == list[#list].t then list[#list] = batch[1] k = 2 end
    for n = k, #batch do list[#list + 1] = batch[n] end
    merged = list
  else
    while list[i] or batch[k] do
      if not list[i] or batch[k] and batch[k].t <= list[i].t then
        if list[i] and list[i].t == batch[k].t then i = i + 1 end
        merged[#merged + 1], k = batch[k], k + 1
      else
        merged[#merged + 1], i = list[i], i + 1
      end
    end
  end
  while #merged > HISTORY do table.remove(merged, 1) end
  entry.list, entry.version = merged, entry.version + 1
end

local function add_trades(message)
  local list = not message.reset and trades[message.market] or {}
  trades[message.market] = list
  for _, raw in ipairs(message.trades) do
    list[#list + 1] = { t = raw.t, buy = raw.buy, price = tonumber(raw.price), size = tonumber(raw.size) }
  end
  while #list > TRADES_KEPT do table.remove(list, 1) end
end

local function receive(line)
  local message = rex.json.decode(line)
  if not message then return end
  problem = nil
  if type(message.tag) == "number" and replies[message.tag] ~= nil then
    replies[message.tag] = message
  elseif message.type == "account" then
    looks[message.account.name] = message
    redraw()
  elseif message.type == "market" then
    markets[message.market] = message
    redraw(message.market)
  elseif message.type == "candles" then
    merge_candles(message)
    redraw(message.market)
  elseif message.type == "trades" then
    add_trades(message)
    redraw(message.market)
  elseif message.type == "news" then
    news[message.market] = message
    redraw(message.market)
  elseif message.type == "book" then
    books[message.market .. " " .. message.grouping] = message
    redraw(message.market)
  elseif message.type == "views" then
    views = {}
    for _, view in ipairs(message.views) do views[view.id] = view end
    views_version = views_version + 1
    for _, pane in pairs(panes) do retitle(pane) end
    redraw()
  elseif message.type == "error" then
    last_error = message.message
    notice, notice_until = message.message, rex.time.monotonic() + 6
    redraw()
  end
end

local function send(request)
  if connection then connection:write(rex.json.encode(request) .. "\n") end
end

local function send_open()
  local ids = {}
  for _, pane in pairs(panes) do ids[#ids + 1] = pane.state.view end
  send{ op = "open", views = rex.json.array(ids) }
end

-- Sends a request and waits for its answer. Only for a pane's own callbacks,
-- which hold up nothing but that pane.
local function ask(request)
  if not connection then return nil, "not connected" end
  last_tag = last_tag + 1
  local tag = last_tag
  request.tag, replies[tag] = tag, false
  send(request)
  local give_up = rex.time.monotonic() + 30
  while not replies[tag] and connection and rex.time.monotonic() < give_up do rex.sleep(0.05) end
  local reply = replies[tag]
  replies[tag] = nil
  if not reply then return nil, "no answer" end
  if reply.type == "error" then return nil, reply.message end
  return reply
end

local function change(view, fields) send{ op = "view_change", id = view.id, change = fields } end

-- Keeps one `opentrade attach` running for all panes, for as long as any is open.
--
-- Rex ends a command when the callback that started it returns, so this has to
-- wait for it. It can't be a pane's own callback, because Rex runs those one at
-- a time and the keys would freeze. Callbacks from rex.after share one queue
-- for the whole plugin, so there is room for exactly one of these.
local function supervise()
  while next(panes) do
    local pending = ""
    local command, err = rex.exec.start({ BIN, "attach" }, {
      stdin = true,
      -- In a block plugin, Rex otherwise stops a command after 30 seconds.
      timeout = 365 * 24 * 3600,
      stdout = function(chunk)
        -- Chunks split anywhere, so keep the unfinished last line.
        pending = pending .. chunk
        local lines, rest = pending:match("^(.*\n)([^\n]*)$")
        if not lines then return end
        pending = rest
        for line in lines:gmatch("[^\n]+") do receive(line) end
      end,
    })
    if command then
      connection = command
      send_open()
      for _, pane in pairs(panes) do
        if pane.state.account then send{ op = "account", name = pane.state.account } end
      end
      local result = command:wait()
      connection = nil
      err = (result.stderr or ""):match("Error: ([^\n]+)")
        or "opentrade attach " .. (result.timed_out and "timed out"
          or result.signal and "was stopped by " .. result.signal
          or "exited with code " .. tostring(result.code))
    end
    if next(panes) then
      problem = tostring(err)
      rex.log("opentrade: " .. problem)
      redraw()
      rex.sleep(RETRY_SECS)
    end
  end
  supervising = false
end

-- Candle math -----------------------------------------------------------------

local MINUTES = { ["1m"] = 1, ["5m"] = 5, ["15m"] = 15, ["1h"] = 60, ["4h"] = 240, ["1d"] = 1440 }
local DAY = 86400000

-- Each function returns a list of value arrays, one value per candle, with nil
-- where there isn't enough data yet.
local STUDIES = {}

function STUDIES.sma(candles, n)
  local values, sum = {}, 0
  for i, candle in ipairs(candles) do
    sum = sum + candle.c - (i > n and candles[i - n].c or 0)
    if i >= n then values[i] = sum / n end
  end
  return { values }
end

local function ema(input, n, count)
  local values, sum, seen, last = {}, 0, 0, nil
  for i = 1, count do
    local value = input[i]
    if value then
      seen = seen + 1
      if last then
        last = last + (value - last) * 2 / (n + 1)
      else
        sum = sum + value
        if seen == n then last = sum / n end
      end
      values[i] = last
    end
  end
  return values
end

local function closes_of(candles)
  local closes = {}
  for i, candle in ipairs(candles) do closes[i] = candle.c end
  return closes
end

function STUDIES.ema(candles, n) return { ema(closes_of(candles), n, #candles) } end

function STUDIES.bb(candles, n)
  local middle, upper, lower = STUDIES.sma(candles, n)[1], {}, {}
  for i = n, #candles do
    local sum = 0
    for k = i - n + 1, i do sum = sum + (candles[k].c - middle[i]) ^ 2 end
    local spread = 2 * math.sqrt(sum / n)
    upper[i], lower[i] = middle[i] + spread, middle[i] - spread
  end
  return { upper, lower }
end

-- Starts over at midnight UTC. A day we only have part of is left out, since
-- its average would be wrong.
function STUDIES.vwap(candles, _, interval)
  local values, day, money, volume = {}, nil, 0, 0
  if MINUTES[interval] >= 240 then return { values } end
  for i, candle in ipairs(candles) do
    local today = floor(candle.t / DAY)
    if today ~= day then
      local whole = day ~= nil or candle.t % DAY == 0
      day, money, volume = today, whole and 0 or nil, 0
    end
    if money then
      money = money + (candle.h + candle.l + candle.c) / 3 * candle.v
      volume = volume + candle.v
      if volume > 0 then values[i] = money / volume end
    end
  end
  return { values }
end

function STUDIES.rsi(candles, n)
  local values, gain, loss = {}, 0, 0
  for i = 2, #candles do
    local move = candles[i].c - candles[i - 1].c
    local rise, fall = max(move, 0), max(-move, 0)
    if i <= n + 1 then
      gain, loss = gain + rise / n, loss + fall / n
    else
      gain, loss = (gain * (n - 1) + rise) / n, (loss * (n - 1) + fall) / n
    end
    if i > n then values[i] = gain + loss == 0 and 50 or 100 * gain / (gain + loss) end
  end
  return { values }
end

function STUDIES.macd(candles)
  local closes, count = closes_of(candles), #candles
  local fast, slow, line = ema(closes, 12, count), ema(closes, 26, count), {}
  for i = 1, count do line[i] = fast[i] and slow[i] and fast[i] - slow[i] end
  local signal, bars = ema(line, 9, count), {}
  for i = 1, count do bars[i] = line[i] and signal[i] and line[i] - signal[i] end
  return { line, signal, bars }
end

-- `entry` is a candle series: { list, version, interval, cache }.
local function study(entry, spec)
  local saved = entry.cache[spec]
  if not saved or saved.version ~= entry.version then
    local kind, n = spec:match("^(%a+):?(%d*)$")
    saved = { version = entry.version, values = STUDIES[kind](entry.list, tonumber(n), entry.interval) }
    entry.cache[spec] = saved
  end
  return saved.values
end

-- Candles merged `size` at a time, for zooming out. Each keeps the index of its
-- last member, which is where indicator values are read.
local function grouped(entry, size)
  local key = "group" .. size
  local saved = entry.cache[key]
  if saved and saved.version == entry.version then return saved.items end
  local items, span, slot = {}, MINUTES[entry.interval] * 60000 * size, nil
  for i, candle in ipairs(entry.list) do
    local item = items[#items]
    if size > 1 and item and floor(candle.t / span) == slot then
      item.h, item.l, item.c = max(item.h, candle.h), min(item.l, candle.l), candle.c
      item.v, item.last = item.v + candle.v, i
    else
      slot = floor(candle.t / span)
      items[#items + 1] = { t = candle.t, o = candle.o, h = candle.h, l = candle.l, c = candle.c, v = candle.v, last = i }
    end
  end
  entry.cache[key] = { version = entry.version, items = items }
  return items
end

-- The index of the last item at or before a time.
local function index_at(items, t)
  local low, high = 1, #items
  while low < high do
    local middle = math.ceil((low + high) / 2)
    if items[middle].t <= t then low = middle else high = middle - 1 end
  end
  return low
end

-- Chart -----------------------------------------------------------------------

-- Each cell is two halves, and each half is body (b), wick (w) or empty (_).
local GLYPHS = { bb = "█", ww = "│", wb = "▄", bw = "▀", b_ = "▀", _b = "▄", w_ = "╵", _w = "╷" }
-- Candles per bar, columns per bar, and how far a body reaches from its middle.
-- There is always a gap between bars: without one, bodies and wicks look alike.
local ZOOMS = {
  { size = 16, step = 2, reach = 0 }, { size = 8, step = 2, reach = 0 }, { size = 4, step = 2, reach = 0 },
  { size = 2, step = 2, reach = 0 }, { size = 1, step = 2, reach = 0 }, { size = 1, step = 4, reach = 1 },
  { size = 1, step = 6, reach = 2 },
}
local DEFAULT_ZOOM = 5
-- `pane.fit` is the furthest out that still fills the chart, `pane.zoom` what was asked for.
local function zoom_level(pane) return max(pane.zoom or DEFAULT_ZOOM, pane.fit or 1) end
local function zoom_of(pane) return ZOOMS[zoom_level(pane)] end

local function tick_step(range, count)
  local raw = range / max(1, count)
  local power = 10 ^ floor(math.log10(raw))
  for _, m in ipairs{ 1, 2, 5, 10 } do
    if m * power >= raw then return m * power end
  end
end

-- Round label spacings, in minutes.
local TIME_STEPS = { 5, 10, 15, 30, 60, 120, 240, 360, 720, 1440, 2880, 7200, 14400, 43200, 86400 }

-- Rows `from`..`to` of a canvas, as a canvas that shares its cells.
local function rows_of(c, from, height, width)
  local part = { width = width, height = height, chars = {}, styles = {} }
  for y = 1, height do part.chars[y], part.styles[y] = c.chars[from + y - 1], c.styles[from + y - 1] end
  return part
end

-- Joins one value per bar into dot rows for braille_line. `column` gives a
-- bar's middle column and `row` a value's dot row, or nil when out of range.
local function trace(values, items, first, last, step, column, row, width)
  local ys = {}
  for i = max(first, 2), last do
    local now, before = values[items[i].last], values[items[i - 1].last]
    if now and before then
      for d = 0, step * 2 - 1 do
        local x = (column(i) - 1) * 2 + 1 - d
        if x >= 1 and x <= width * 2 then ys[x] = row(now + (before - now) * d / (step * 2)) end
      end
    end
  end
  return ys
end

local function yesterday_range(market)
  local entry = series[series_key(market, "15m")]
  if not entry then return end
  local today, high, low, count = floor(rex.time.now() * 1000 / DAY), -math.huge, math.huge, 0
  for _, candle in ipairs(entry.list) do
    if floor(candle.t / DAY) == today - 1 then high, low, count = max(high, candle.h), min(low, candle.l), count + 1 end
  end
  if count == 96 then return high, low end
end

local function range_24h(market)
  local entry = series[series_key(market, "15m")]
  if not entry then return end
  local since, high, low = rex.time.now() * 1000 - DAY, -math.huge, math.huge
  for _, candle in ipairs(entry.list) do
    if candle.t >= since then high, low = max(high, candle.h), min(low, candle.l) end
  end
  if high > 0 then return high, low end
end

-- Draws the whole chart. Returns the bar to describe in the heading, the one
-- before it, and legend entries.
local function draw_chart(frame, pane, view, market)
  local entry = series[series_key(market, view.interval)]
  if not entry or #entry.list < 2 then
    frame:print(1, 1, dim("loading candles…"))
    return
  end
  if frame.height < 5 or frame.width < 24 then return end
  local decimals = decimals_for(entry.list[#entry.list].c)
  local width, height = frame.width - #fixed(entry.list[#entry.list].h, decimals) - 2, frame.height - 1
  -- A market with a short history would leave most of a zoomed out chart empty.
  pane.fit = 1
  while pane.fit < #ZOOMS and #entry.list / ZOOMS[pane.fit].size * ZOOMS[pane.fit].step < width - 1 do pane.fit = pane.fit + 1 end
  local zoom = zoom_of(pane)
  local items = grouped(entry, zoom.size)
  local newest = items[#items]
  local c = canvas(frame.width, frame.height)

  -- Rows: price, volume, then a panel for each oscillator.
  local panels, overlays, profile = {}, {}, false
  for _, spec in ipairs(view.indicators) do
    local kind = spec:match("^%a+")
    if kind == "vp" then profile = true
    elseif kind == "rsi" or kind == "macd" then panels[#panels + 1] = spec
    else overlays[#overlays + 1] = spec end
  end
  local panel_height = max(4, min(8, floor(height / 7)))
  while #panels > 0 and height - #panels * (panel_height + 1) < 10 do table.remove(panels) end
  local above = height - #panels * (panel_height + 1)
  local volume_height = above >= 10 and max(2, min(6, floor(above / 7))) or 0
  local plot_height = above - volume_height

  -- Which bars are visible.
  local count = min(#items, floor((width - 1) / zoom.step))
  local last = pane.right_t and index_at(items, pane.right_t) or #items
  local cursor = pane.cursor and index_at(items, pane.cursor)
  if cursor then
    if cursor > last then last = cursor elseif cursor < last - count + 1 then last = cursor + count - 1 end
  end
  last = min(#items, max(last, count))
  local first = max(1, last - count + 1)
  pane.right_t = last < #items and items[last].t or nil
  pane.visible = count
  local function column(i) return width - (last - i) * zoom.step - zoom.reach end

  local low, high, busiest = math.huge, -math.huge, 0
  for i = first, last do
    low, high, busiest = min(low, items[i].l), max(high, items[i].h), max(busiest, items[i].v)
  end

  -- Other markets, scaled so that equal % moves line up.
  local legend, comparisons = {}, {}
  for n, other in ipairs(view.compare) do
    local their = series[series_key(other, view.interval)]
    local values, base, latest = {}, nil, nil
    if their and #their.list > 0 then
      local at, list = index_at(their.list, items[first].t), their.list
      for i = first, last do
        while list[at + 1] and list[at + 1].t <= entry.list[items[i].last].t do at = at + 1 end
        if list[at].t >= items[i].t then
          base = base or list[at].c
          latest = list[at].c / base
          local value = items[first].c * latest
          values[items[i].last], low, high = value, min(low, value), max(high, value)
        end
      end
    end
    local paint = COMPARE[(n - 1) % #COMPARE + 1]
    comparisons[n] = { values = values, paint = paint }
    legend[#legend + 1] = paint(string.format("%s %s  ", other, latest and string.format("%+.2f%%", (latest - 1) * 100) or "…"))
  end

  local pad = max((high - low) * 0.04, high * 1e-6)
  low, high = low - pad, high + pad
  pane.row_value = (high - low) / plot_height
  -- What the mouse needs to tell which candle and price it is on.
  pane.plot = { width = width, height = plot_height, first = first, last = last, step = zoom.step, reach = zoom.reach, high = high }
  local function depth(p) return (high - p) / (high - low) end
  local function row(p) return min(plot_height, floor(depth(p) * plot_height) + 1) end
  local function inside(p) return p and p > low and p < high end
  local function dots(p) return p >= low and p <= high and depth(p) * plot_height * 4 or nil end
  local function across(y, char, paint) for x = 1, width do put(c, x, y, char, paint) end end
  local function tag(p, text, paint) put_text(c, width + 1, row(p), " " .. text .. " ", paint) end

  -- Grid and price labels.
  local step = tick_step(high - low, plot_height / 5)
  local label_decimals = max(0, -floor(math.log10(step) + 1e-9))
  local tick = math.ceil(low / step) * step
  while tick <= high do
    across(row(tick), "┈", grid)
    put_text(c, width + 2, row(tick), fixed(tick, label_decimals), dim)
    tick = tick + step
  end

  -- Volume by price, from the left: where trading happened in this window.
  if profile and plot_height >= 8 then
    local bins, most = {}, 0
    for y = 1, plot_height do bins[y] = 0 end
    for i = first, last do
      local top, bottom = row(items[i].h), row(items[i].l)
      for y = top, bottom do
        bins[y] = bins[y] + items[i].v / (bottom - top + 1)
        most = max(most, bins[y])
      end
    end
    for y = 1, plot_height do
      local eighths = most > 0 and round(bins[y] / most * width * 0.22 * 8) or 0
      local paint = bins[y] == most and profile_peak or profile_bar
      for x = 1, math.ceil(eighths / 8) do put(c, x, y, SIDEWAYS[min(8, eighths - (x - 1) * 8)], paint) end
    end
  end

  -- Time labels, on round times in local time.
  local minutes = MINUTES[view.interval] * zoom.size
  local stamp = last - first > 0 and (items[last].t - items[first].t) / 60000 or 0
  local label_format = view.interval == "1d" and "%d %b" or stamp > 2880 and "%d %b %H:%M" or "%H:%M"
  local label_width = #os.date(label_format, 0)
  local spacing = TIME_STEPS[#TIME_STEPS]
  for _, candidate in ipairs(TIME_STEPS) do
    if candidate / minutes * zoom.step >= label_width + 5 then spacing = candidate break end
  end
  local function local_minutes(t)
    local here, utc = os.date("*t", floor(t / 1000)), os.date("!*t", floor(t / 1000))
    return t / 60000 + (view.interval == "1d" and 0 or ((here.hour - utc.hour) * 60 + here.min - utc.min))
  end
  local offset = local_minutes(items[last].t) - items[last].t / 60000
  for i = max(first, 2), last do
    local now, before = items[i].t / 60000 + offset, items[i - 1].t / 60000 + offset
    if floor(now / spacing) ~= floor(before / spacing) then
      local x = column(i) - floor(label_width / 2)
      if x >= 1 and x + label_width <= width then
        put_text(c, x, height + 1, os.date(view.interval == "1d" and "!" .. label_format or label_format, floor(items[i].t / 1000)), dim)
      end
    end
  end

  if volume_height > 0 and busiest > 0 then
    for i = first, last do
      local eighths = max(1, round(items[i].v / busiest * (volume_height * 8 - 4)))
      local paint = items[i].c >= items[i].o and up_soft or down_soft
      for y = 0, math.ceil(eighths / 8) - 1 do
        for x = column(i) - zoom.reach, column(i) + zoom.reach do
          put(c, x, above - y, EIGHTHS[min(8, eighths - y * 8)], paint)
        end
      end
    end
  end

  -- Lines at prices that matter: yesterday's range, then your own levels.
  local rising = newest.c >= newest.o
  local day_high, day_low
  if view.interval ~= "1d" then day_high, day_low = yesterday_range(market) end
  for _, line in ipairs{ { day_high, "yesterday high" }, { day_low, "yesterday low" } } do
    if inside(line[1]) then
      across(row(line[1]), "╌", day_line)
    end
  end
  if inside(newest.c) then across(row(newest.c), "┈", rising and up_soft or down_soft) end
  for _, level in ipairs(view.levels) do
    local p = tonumber(level.price)
    if inside(p) then across(row(p), "─", level_line) end
  end

  for i = first, last do
    local item = items[i]
    local function half(p) return round(depth(p) * plot_height * 2) end
    local top, bottom = half(max(item.o, item.c)), half(min(item.o, item.c))
    -- A candle that barely moved still gets a visible body.
    if top == bottom then bottom = top + 1 end
    local wick_top, wick_bottom = min(top, half(item.h)), max(bottom, half(item.l))
    local paint, x = item.c >= item.o and up or down, column(i)
    local function part(k)
      return (k >= top and k < bottom and "b") or (k >= wick_top and k < wick_bottom and "w") or "_"
    end
    for y = floor(wick_top / 2), min(plot_height - 1, floor((wick_bottom - 1) / 2)) do
      local upper, lower = part(y * 2), part(y * 2 + 1)
      put(c, x, y + 1, GLYPHS[upper .. lower], paint)
      local side = GLYPHS[(upper == "b" and "b" or "_") .. (lower == "b" and "b" or "_")]
      for d = 1, side and zoom.reach or 0 do
        put(c, x - d, y + 1, side, paint)
        put(c, x + d, y + 1, side, paint)
      end
    end
  end

  -- Averages and comparisons, behind the candles.
  local plot = rows_of(c, 1, plot_height, width)
  local at = items[cursor or last].last
  for n, spec in ipairs(overlays) do
    local paint, shown = LINES[(n - 1) % #LINES + 1], nil
    for _, values in ipairs(study(entry, spec)) do
      braille_line(plot, trace(values, items, first, last, zoom.step, column, dots, width), width * 2, paint)
      shown = shown or values[at]
    end
    legend[#legend + 1] = paint(spec:upper():gsub(":", " ") .. " " .. (shown and fixed(shown, decimals) or "–") .. "  ")
  end
  for _, other in ipairs(comparisons) do
    braille_line(plot, trace(other.values, items, first, last, zoom.step, column, dots, width), width * 2, other.paint)
  end

  -- Oscillators.
  for n, spec in ipairs(panels) do
    local from = above + (n - 1) * (panel_height + 1) + 1
    for x = 1, width do put(c, x, from, "─", grid) end
    local panel, values = rows_of(c, from + 1, panel_height, width), study(entry, spec)
    if spec == "macd" then
      local line, signal, bars, reach = values[1], values[2], values[3], 0
      for i = first, last do
        local k = items[i].last
        reach = max(reach, math.abs(line[k] or 0), math.abs(signal[k] or 0), math.abs(bars[k] or 0))
      end
      if reach > 0 then
        local halves = panel_height -- each side of zero, in half rows
        for i = first, last do
          local value = bars[items[i].last]
          local size = value and round(math.abs(value) / reach * halves) or 0
          local from_unit = size > 0 and value > 0 and halves - size or halves
          local function filled(unit) return unit >= from_unit and unit < from_unit + size end
          for y = 1, panel_height do
            local upper, lower = filled(y * 2 - 2), filled(y * 2 - 1)
            if upper or lower then
              put(panel, column(i), y, upper and lower and "█" or upper and "▀" or "▄", value > 0 and up_soft or down_soft)
            end
          end
        end
        local function to_dots(v) return (0.5 - v / reach / 2) * (panel_height * 4 - 1) end
        braille_line(panel, trace(line, items, first, last, zoom.step, column, to_dots, width), width * 2, LINES[2])
        braille_line(panel, trace(signal, items, first, last, zoom.step, column, to_dots, width), width * 2, LINES[1])
      end
      put_text(c, 1, from, "MACD 12 26 9 ", dim)
      if line[at] then put_text(c, 14, from, string.format("%+." .. decimals .. "f ", line[at]), LINES[2]) end
    else
      local function to_dots(v) return (100 - v) / 100 * (panel_height * 4 - 1) end
      for _, guide in ipairs{ 70, 30 } do
        local y = floor(to_dots(guide) / 4) + 1
        for x = 1, width do put(panel, x, y, "┈", grid) end
        put_text(panel, width + 2, y, "", dim)
        put_text(c, width + 2, from + y, tostring(guide), dim)
      end
      braille_line(panel, trace(values[1], items, first, last, zoom.step, column, to_dots, width), width * 2, LINES[3])
      put_text(c, 1, from, spec:upper():gsub(":", " ") .. " ", dim)
      local value = values[1][at]
      if value then put_text(c, 8, from, string.format("%.1f ", value), value >= 70 and down or value <= 30 and up or LINES[3]) end
    end
  end

  -- Labels go on top of everything.
  for _, line in ipairs{ { day_high, "yesterday high" }, { day_low, "yesterday low" } } do
    if inside(line[1]) then put_text(c, 2, row(line[1]), " " .. line[2] .. " ", dim) end
  end
  for _, level in ipairs(view.levels) do
    local p = tonumber(level.price)
    if inside(p) then
      if level.label ~= "" then put_text(c, 2, row(p), " " .. level.label .. " ", level_line) end
      tag(p, fixed(p, decimals), level_tag)
    end
  end
  if inside(newest.c) then tag(newest.c, fixed(newest.c, decimals), rising and up_tag or down_tag) end

  local picked = cursor and items[cursor]
  if picked then
    local x, p = column(cursor), pane.cursor_p or picked.c
    local y = inside(p) and row(p)
    local function mark(cx, cy, char)
      if not c.chars[cy][cx] or BEHIND[c.styles[cy][cx]] then put(c, cx, cy, char, cross) end
    end
    for i = 1, height do mark(x, i, "┊") end
    if y then
      for i = 1, width do mark(i, y, "┄") end
      tag(p, fixed(p, decimals), cross_tag)
    end
    local label = " " .. os.date("%d %b %H:%M", floor(picked.t / 1000)) .. " "
    put_text(c, max(1, min(width - #label, x - floor(#label / 2))), height + 1, label, cross_tag)
  elseif pane.right_t then
    put_text(c, width - 15, height + 1, " end: go live ", cross_tag)
  end
  flush(c, frame)
  return items[cursor or last], items[(cursor or last) - 1], legend
end

-- The row above a chart: the bar's prices, then what each line is.
local function draw_bar_row(frame, y, bar, before, legend)
  if not bar then return end
  local d, paint = decimals_for(bar.c), bar.c >= bar.o and up or down
  local move = before and (bar.c / before.c - 1) * 100
  frame:print(1, y, dim("O "), paint(fixed(bar.o, d)), dim(" H "), paint(fixed(bar.h, d)), dim(" L "), paint(fixed(bar.l, d)),
    dim(" C "), paint(fixed(bar.c, d)), paint(move and string.format(" %+.2f%%", move) or ""), dim(" V "), compact(bar.v), "   ",
    table.unpack(legend))
end

-- A line with a darker area under it.
local function draw_area(frame, candles)
  local width, height = frame.width, frame.height
  local count = min(#candles, width * 2)
  if count < 2 then return end
  local first, low, high = #candles - count, math.huge, -math.huge
  for i = first + 1, #candles do low, high = min(low, candles[i].c), max(high, candles[i].c) end
  local range = high > low and high - low or 1
  local rising = candles[#candles].c >= candles[first + 1].c
  local c, ys = canvas(width, height), {}
  for x = 1, width * 2 do
    local at = first + 1 + (x - 1) * (count - 1) / (width * 2 - 1)
    local i = floor(at)
    local next_close = candles[min(i + 1, #candles)].c
    local value = candles[i].c + (next_close - candles[i].c) * (at - i)
    ys[x] = (high - value) / range * (height * 4 - 1)
  end
  braille_line(c, ys, width * 2, rising and up or down)
  for x = 1, width do
    local lowest = 0
    for y = 1, height do if c.chars[y][x] then lowest = y end end
    for y = lowest + 1, height do
      put(c, x, y, "⣿", y - lowest <= 1 and (rising and up_soft or down_soft) or (rising and up_faint or down_faint))
    end
  end
  flush(c, frame)
end

-- Views -----------------------------------------------------------------------

local function change_24h(data)
  local mid, prev = tonumber(data.mid), tonumber(data.stats.prev_day)
  local percent = mid and prev and prev ~= 0 and (mid / prev - 1) * 100
  if not percent then return dim, "" end
  return percent >= 0 and up or down, string.format("%s %+.2f%%", percent >= 0 and "▲" or "▼", percent)
end

-- Whatever goes wrong upstream, an old price must never look live.
local function status_of(data)
  if data.status == "live" and type(data.received_ms) == "number" and rex.time.now() * 1000 - data.received_ms > 10000 then
    return "stale"
  end
  return data.status
end

local function title_row(body, data, extra)
  local paint, percent = change_24h(data)
  local state = status_of(data)
  local status = STATUS[state] or { warn, state }
  body:print(1, 1, bold(data.market), extra and dim(" " .. extra) or "", "  ",
    (state == "live" and bold or dim)(price(data.mid)), "  ", paint(percent), dim(" 24h"))
  body:print_right(1, status[1](status[2]))
end

local function draw_candle_view(pane, body, view, data)
  title_row(body, data, view.interval)
  local high, low = range_24h(data.market)
  if high and body.width >= 70 then
    local d = decimals_for(high)
    body:print(1, 2, dim("24h high "), fixed(high, d), dim("  low "), fixed(low, d), dim("  vol $"), compact(tonumber(data.stats.day_volume_usd)))
  end
  local _, chart = body:cut_top(3)
  draw_bar_row(body, 3, draw_chart(chart, pane, view, data.market))
end

-- The book as a ladder: asks above, bids below, best prices in the middle. The
-- shading is the running total, and sizes far above the usual are bold.
-- `left` and `top` are where the frame starts in its pane, for clicks.
local function draw_ladder(frame, data, view, pane, left, top)
  local book, grouping = data, view.grouping
  if grouping > 1 then
    book = books[data.market .. " " .. grouping]
    if not book or #book.bids == 0 then return frame:print(1, 1, dim("loading book…")) end
  end
  local rows = min(floor((frame.height - 3) / 2), #book.asks, #book.bids)
  if rows < 1 or frame.width < 24 then return end
  local width, sizes = frame.width, {}
  local function side(levels)
    local list, total = {}, 0
    for i = 1, rows do
      local size = tonumber(levels[i].size)
      total = total + size
      sizes[#sizes + 1] = size
      list[i] = { price = levels[i].price, size = size, total = total }
    end
    return list, total
  end
  local asks, ask_total = side(book.asks)
  local bids, bid_total = side(book.bids)
  table.sort(sizes)
  -- Every price to the same number of decimals, so they line up.
  local places = 0
  for _, list in ipairs{ asks, bids } do
    for _, level in ipairs(list) do places = max(places, #(level.price:match("%.(%d*[1-9])") or "")) end
  end
  local function shown(level) return fixed(tonumber(level.price), places) end
  local large = max(sizes[math.ceil(#sizes / 2)] * 4, sizes[#sizes] * 0.4)
  local most = max(ask_total, bid_total, 1e-12)
  local price_width = max(9, #shown(asks[rows]))
  local size_width = floor((width - price_width - 1) / 2)
  local total_width = width - price_width - size_width - 1
  local function line(y, level, shade, shade_bold, paint, paint_bold)
    local text = string.format("%-" .. price_width .. "s%" .. size_width .. "s%" .. total_width .. "s ",
      shown(level), compact(level.size), compact(level.total))
    local filled = max(1, round(level.total / most * width))
    local is_large = level.size >= large
    local cut = width - filled
    -- The bar grows from the right, under the totals.
    frame:print(1, y, (is_large and paint_bold or paint)(text:sub(1, cut)), (is_large and shade_bold or shade)(text:sub(cut + 1)))
  end
  pane.ladder = { left = left, right = left + width }
  local step = grouping > 1 and string.format("  ×%d", grouping) or ""
  frame:print(1, 1, dim(string.format("%-" .. price_width .. "s%" .. size_width .. "s%" .. total_width .. "s", "price" .. step, "size", "total")))
  for i = 1, rows do
    line(rows - i + 2, asks[i], down_row, down_row_bold, down, down_bold)
    line(rows + 2 + i, bids[i], up_row, up_row_bold, up, up_bold)
    pane.ladder[top + rows - i + 2] = { side = "sell", price = asks[i].price }
    pane.ladder[top + rows + 2 + i] = { side = "buy", price = bids[i].price }
  end
  local spread = tonumber(data.asks[1].price) - tonumber(data.bids[1].price)
  local change_paint = change_24h(data)
  frame:print(1, rows + 2, change_paint(rex.text.pad(price(data.mid), price_width)), dim(string.format("  %.2f bps wide", spread / tonumber(data.mid) * 1e4)))
  local share = bid_total / (bid_total + ask_total)
  local filled = round(share * (width - 12))
  if frame.height >= rows * 2 + 3 then
    frame:print(1, rows * 2 + 3, up(string.format("%3.0f%% ", share * 100)), up(string.rep("━", filled)),
      down(string.rep("━", width - 12 - filled)), down(string.format(" %3.0f%%", (1 - share) * 100)))
  end
end

-- Trades as they happen, newest first. Fills of one order show as one row.
local function draw_tape(frame, market)
  local list = trades[market] or {}
  local orders, bought, sold = {}, 0, 0
  for _, trade in ipairs(list) do
    local value = trade.size * trade.price
    if trade.buy then bought = bought + value else sold = sold + value end
    local order = orders[#orders]
    if order and order.t == trade.t and order.buy == trade.buy then
      order.size, order.price = order.size + trade.size, trade.price
    else
      orders[#orders + 1] = { t = trade.t, buy = trade.buy, size = trade.size, price = trade.price }
    end
  end
  if #orders == 0 then return frame:print(1, 1, dim("waiting for trades…")) end
  local values = {}
  for i, order in ipairs(orders) do values[i] = order.size * order.price end
  table.sort(values)
  local large = max(values[math.ceil(#values * 0.95)], 1)
  frame:print(1, 1, dim("trades"))
  local share = bought / (bought + sold) * 100
  frame:print_right(1, (share >= 50 and up or down)(string.format("%.0f%% buying ", share)))
  local d = decimals_for(orders[#orders].price)
  for y = 2, frame.height do
    local order = orders[#orders - y + 2]
    if not order then return end
    local value = order.size * order.price
    local text = string.format(" %-10s%" .. max(1, floor((frame.width - 21) / 2)) .. "s %" .. max(1, math.ceil((frame.width - 21) / 2) - 1) .. "s",
      fixed(order.price, d), compact(order.size), "$" .. compact(value))
    local paint = order.buy and up or down
    if value >= large then paint = order.buy and up_row_bold or down_row_bold end
    frame:print(1, y, dim(os.date("%H:%M:%S", floor(order.t / 1000))), paint(text .. " "))
  end
end

local function draw_market_view(pane, body, view, data)
  local stats, mid = data.stats, tonumber(data.mid)
  local funding, interest = tonumber(stats.funding), tonumber(stats.open_interest)
  title_row(body, data, view.interval)
  local spans, high, low = {}, range_24h(data.market)
  if high then
    local d = decimals_for(high)
    spans = { dim("24h high "), fixed(high, d), dim("  low "), fixed(low, d), "  " }
  end
  spans[#spans + 1], spans[#spans + 2] = dim("vol $"), compact(tonumber(stats.day_volume_usd))
  -- Spot markets have none.
  if interest then spans[#spans + 1], spans[#spans + 2] = dim("  OI $"), compact(interest * mid) end
  if funding and stats.next_funding_ms then
    local left = max(0, stats.next_funding_ms / 1000 - rex.time.now())
    spans[#spans + 1] = dim("  funding ")
    spans[#spans + 1] = (funding >= 0 and up or down)(string.format("%.4f%%", funding * 100))
    spans[#spans + 1] = dim(string.format(" in %d:%02d", floor(left / 60), floor(left % 60)))
  end
  body:print(1, 2, table.unpack(spans))

  local _, rest = body:cut_top(3)
  local chart
  if rest.width >= 84 then
    local side
    chart, side = rest:cut_right(35)
    local _, column = side:cut_left(2)
    local ladder, tape = column:cut_top(min(43, floor(column.height * 0.6)))
    draw_ladder(ladder, data, view, pane, body.width - ladder.width, 3)
    draw_tape(tape, data.market)
  else
    local bottom
    chart, bottom = rest:cut_bottom(max(7, floor(rest.height * 0.42)))
    if bottom.width >= 56 then
      local left, right = bottom:cut_left(floor(bottom.width / 2) - 1)
      local _, tape = right:cut_left(2)
      draw_ladder(left, data, view, pane, 0, 3 + chart.height)
      draw_tape(tape, data.market)
    else
      draw_ladder(bottom, data, view, pane, 0, 3 + chart.height)
    end
  end
  draw_bar_row(body, 3, draw_chart(chart, pane, view, data.market))
end

-- How much size rests between the middle and each price, bids left, asks right.
local function draw_depth_view(_, body, view, data)
  title_row(body, data)
  local mid = tonumber(data.mid)
  local book = view.grouping > 1 and books[data.market .. " " .. view.grouping] or data
  local bids, asks = book.bids, book.asks
  if not mid or #bids == 0 or #asks == 0 then return end
  local function totals(levels)
    local list, sum = {}, 0
    for i, level in ipairs(levels) do
      sum = sum + tonumber(level.size)
      list[i] = { price = tonumber(level.price), total = sum }
    end
    return list, sum
  end
  local bid_list, bid_total = totals(bids)
  local ask_list, ask_total = totals(asks)
  local largest = max(bid_total, ask_total)
  if largest == 0 then return end

  -- The balance between the two sides, as one bar.
  local share = bid_total / (bid_total + ask_total)
  local filled = round(share * body.width)
  body:print(1, 3, up(string.rep("━", filled)), down(string.rep("━", body.width - filled)))
  body:print(1, 4, up(string.format("bids %s  %.0f%%", compact(bid_total), share * 100)))
  body:print_right(4, down(string.format("%.0f%%  asks %s", (1 - share) * 100, compact(ask_total))))

  local _, rest = body:cut_top(5)
  local width, height = rest.width, rest.height - 1
  if height < 3 then return end
  local range = max(mid - bid_list[#bid_list].price, ask_list[#ask_list].price - mid)
  local c, middle = canvas(width, height + 1), width / 2
  for x = 1, width do
    local p = mid + (x - 0.5 - middle) / middle * range
    local is_bid, total = p < mid, 0
    for _, level in ipairs(is_bid and bid_list or ask_list) do
      if is_bid and level.price < p or not is_bid and level.price > p then break end
      total = level.total
    end
    local eighths = round(total / largest * (height * 8 - 2))
    local rows = math.ceil(eighths / 8)
    for y = 0, rows - 1 do
      local depth = rows - y
      local paint = depth <= 1 and (is_bid and up or down) or depth <= 1 + height / 3 and (is_bid and up_soft or down_soft)
        or (is_bid and up_faint or down_faint)
      put(c, x, height - y, EIGHTHS[min(8, eighths - y * 8)], paint)
    end
  end
  local d = decimals_for(mid)
  local center, right = fixed(mid, d), fixed(mid + range, d)
  put_text(c, 1, height + 1, fixed(mid - range, d), dim)
  put_text(c, floor(middle - #center / 2) + 1, height + 1, center, bold)
  put_text(c, width - #right + 1, height + 1, right, dim)
  flush(c, rest)
end

local function draw_watchlist_view(_, body, view)
  local count = #view.markets
  local row_height = max(1, min(5, floor((body.height - 1) / count)))
  local chart_height = row_height >= 3 and row_height - 1 or row_height
  body:print(1, 1, dim(rex.text.pad("market", 9) .. rex.text.pad("price", 13) .. rex.text.pad("24h", 10) .. view.interval .. " candles"))
  local _, rows = body:cut_top(1)
  for i, market in ipairs(view.markets) do
    if rows.height < 1 then return end
    local row
    row, rows = rows:cut_top(min(row_height, rows.height))
    local data = markets[market]
    row:print(1, 1, bold(rex.text.truncate(market, 8)))
    if data and type(data.mid) == "string" then
      local paint, percent = change_24h(data)
      row:print(10, 1, (status_of(data) == "live" and bold or dim)(price(data.mid)))
      row:print(23, 1, paint(percent))
      if row.height >= 2 then row:print(10, 2, dim("vol $" .. compact(tonumber(data.stats.day_volume_usd)))) end
      local _, right = row:cut_left(33)
      local entry = series[series_key(market, view.interval)]
      local candles = entry and entry.list
      if status_of(data) ~= "live" then
        local status = STATUS[status_of(data)] or { warn, data.status }
        right:print(1, 1, status[1](status[2]))
      elseif candles and right.width >= 4 then
        local area = right:cut_top(min(chart_height, right.height))
        draw_area(area, candles)
      end
    else
      local status = data and STATUS[data.status] or STATUS.connecting
      row:print(10, 1, status[1](status[2]))
    end
  end
end

-- Every story for a view's markets, newest first. One about several markets
-- appears once, with all their tickers.
local function stories_of(view)
  local stories, by_title = {}, {}
  for _, market in ipairs(view.markets) do
    for _, article in ipairs(news[market] and news[market].articles or {}) do
      local key = article.title:lower():gsub("%W", "")
      if by_title[key] then
        by_title[key].tickers = by_title[key].tickers .. " " .. market
      else
        by_title[key] = { t = article.t, title = article.title, source = article.source, url = article.url, tickers = market }
        stories[#stories + 1] = by_title[key]
      end
    end
  end
  table.sort(stories, function(a, b) return a.t > b.t end)
  return stories
end

local function warn_user(text)
  notice, notice_until = text, rex.time.monotonic() + 6
  redraw()
end

-- Shows the chosen story in the app's floating Quick Look panel. That previews
-- the links a pane is showing and takes no address, which is why the chosen
-- headline is the only link in the list.
local function quick_look(pane)
  local list = rex.call("session.list", {})
  for _, session in ipairs(list and list.sessions or {}) do
    -- Rex doesn't tell a block its session, or which app is showing it.
    local found = rex.call("session.list_blocks", { session_id = session.session_id })
    for _, block in ipairs(found and found.blocks or {}) do
      if block.block_id == pane.id and block.owner then
        local _, err = rex.call("client.perform", {
          client_id = block.owner, session_id = session.session_id, block_id = pane.id, action = "client.quick_look",
        })
        if err then warn_user("Quick Look: " .. tostring(err)) end
        return
      end
    end
  end
  warn_user("no Rex app is showing this pane")
end

local function draw_news_view(pane, body, view)
  local stories, failing, waiting = stories_of(view), nil, false
  for _, market in ipairs(view.markets) do
    if not news[market] then waiting = true elseif type(news[market].problem) == "string" then failing = market end
  end
  body:print(1, 1, bold("News"), "  ", dim(table.concat(view.markets, " ")))
  if failing then body:print_right(1, warn("▲ a feed is failing (" .. failing .. ")")) end
  if #stories == 0 then return body:print(1, 2, dim(waiting and "loading headlines…" or "no recent headlines")) end

  local room = body.height - 1
  pane.pick = max(1, min(#stories, pane.pick or 1))
  local top = max(0, min(pane.pick - ceil(room / 2), #stories - room))
  local single = #view.markets == 1
  local ticker_width = single and 0 or 9
  local source_width = body.width >= 80 and 20 or 0
  for y = 1, min(room, #stories - top) do
    local story, chosen = stories[top + y], top + y == pane.pick
    pane.rows[y + 1] = top + y
    local minutes = max(0, floor(rex.time.now() / 60 - story.t / 60000))
    local age = minutes < 60 and minutes .. "m" or minutes < 1440 and floor(minutes / 60) .. "h" or floor(minutes / 1440) .. "d"
    local title_width = max(1, body.width - 7 - ticker_width - source_width)
    body:print(1, y + 1, chosen and bold("›") or " ", (minutes < 30 and up_bold or dim)(string.format("%4s  ", age)))
    if not single then body:print(8, y + 1, LINES[1](rex.text.truncate(story.tickers, ticker_width - 1))) end
    local title = rex.text.truncate(story.title, title_width - 1)
    local link = chosen and story.url:match("^https?://") and rex.tui.style{ bold = true, link = story.url }
    body:print(8 + ticker_width, y + 1, link and link(title) or title)
    if source_width > 0 then
      body:print(body.width - source_width + 1, y + 1, dim(rex.text.truncate(story.source, source_width)))
    end
  end
end

local DRAW = { candles = draw_candle_view, market = draw_market_view, depth = draw_depth_view }

local function sorted_ids()
  local ids = {}
  for id in pairs(views or {}) do ids[#ids + 1] = id end
  table.sort(ids)
  return ids
end

local function draw_picker(pane, body)
  local ids = sorted_ids()
  body:print(1, 1, bold("Pick a view"), pane.state.view and dim("   " .. pane.state.view .. " no longer exists") or "")
  if #ids == 0 then
    return body:print(1, 3, dim("None yet. Create one: opentrade view new eth --market ETH"))
  end
  pane.pick = max(1, min(#ids, pane.pick or 1))
  for i, id in ipairs(ids) do
    local view = views[id]
    local line = string.format("%-16s %-10s %-4s %s", id, view.kind, view.interval, table.concat(view.markets, " "))
    pane.rows[i + 2] = i
    body:print(1, i + 2, i == pane.pick and bold("› " .. line) or dim("  " .. line))
  end
end

-- Block -----------------------------------------------------------------------

local function attach(pane, id)
  pane.state.view = id
  pane.cursor, pane.cursor_p, pane.right_t = nil, nil, nil
  pane.titled = nil
  if view_of(pane) then retitle(pane) else pane:set_title(id or "OpenTrade") end
  send_open()
  pane:redraw()
end

local function chart_of(pane)
  local view = view_of(pane)
  if not view or (view.kind ~= "candles" and view.kind ~= "market") then return end
  return view, series[series_key(view.markets[1], view.interval)]
end

local function load_history(view, entry, from)
  local oldest = entry.list[1].t
  -- Ask once per oldest candle: no reply means the venue has nothing older.
  if from >= oldest or entry.asked == oldest then return end
  entry.asked = oldest
  send{ op = "history", market = view.markets[1], interval = view.interval, from_ms = max(0, floor(from)) }
end

local function load_if_near_start(pane, view, entry, items, index)
  local visible = pane.visible or 100
  if index - visible < visible then
    load_history(view, entry, entry.list[1].t - 1000 * MINUTES[view.interval] * 60000)
  end
end

local function step_cursor(by)
  return function(pane)
    local view, entry = chart_of(pane)
    if not entry or #entry.list == 0 then return end
    local items = grouped(entry, zoom_of(pane).size)
    local right = pane.right_t and index_at(items, pane.right_t) or #items
    local at = (pane.cursor and index_at(items, pane.cursor) or right + (by < 0 and 1 or 0)) + by
    -- Stepping past the newest candle puts the crosshair away.
    if at > #items then
      pane.cursor, pane.cursor_p, pane.right_t = nil, nil, nil
    else
      at = max(1, at)
      pane.cursor = items[at].t
      load_if_near_start(pane, view, entry, items, at)
    end
    pane:redraw()
  end
end

local function pan(screens)
  return function(pane)
    local view, entry = chart_of(pane)
    if not entry or #entry.list == 0 then return end
    local items = grouped(entry, zoom_of(pane).size)
    local right = pane.right_t and index_at(items, pane.right_t) or #items
    right = max(1, right + round((pane.visible or 50) * screens))
    pane.cursor, pane.cursor_p = nil, nil
    pane.right_t = right < #items and items[right].t or nil
    load_if_near_start(pane, view, entry, items, right)
    pane:redraw()
  end
end

local function step_zoom(by)
  return function(pane)
    pane.zoom = max(1, min(#ZOOMS, zoom_level(pane) + by))
    local view, entry = chart_of(pane)
    -- Everything loaded is already in sight, so the chart zooms out once there is more.
    if by < 0 and entry and #entry.list > 0 and pane.zoom < (pane.fit or 1) then
      load_history(view, entry, entry.list[1].t - 1000 * MINUTES[view.interval] * 60000)
    end
    pane:redraw()
  end
end

-- With the crosshair out, up and down move it. Otherwise they zoom a chart, or
-- move through the list of views.
local function vertical(by)
  return function(pane)
    local view, entry = chart_of(pane)
    if not view_of(pane) or view_of(pane).kind == "news" then
      pane.pick = (pane.pick or 1) - by
    elseif entry and pane.cursor and pane.row_value then
      local items = grouped(entry, zoom_of(pane).size)
      pane.cursor_p = (pane.cursor_p or items[index_at(items, pane.cursor)].c) + by * pane.row_value
    elseif view then
      return step_zoom(by)(pane)
    end
    pane:redraw()
  end
end

local function step_through(field, choices, by, wrap)
  return function(pane)
    local view = view_of(pane)
    if not view then return end
    for i, choice in ipairs(choices) do
      if choice == view[field] then
        local next_choice = choices[wrap and i % #choices + 1 or i + by]
        if next_choice then change(view, { [field] = next_choice }) end
        return
      end
    end
  end
end

local function words(text)
  local list = {}
  for word in (text or ""):gmatch("[^%s,]+") do list[#list + 1] = word end
  return list
end

-- "14:30", "2026-12-01", "2026-12-01 14:30", or "3d" and "12h" ago.
local function parse_time(text)
  local now = os.time()
  local n, unit = text:match("^%-?(%d+)([dh])$")
  if n then return now - tonumber(n) * (unit == "d" and 86400 or 3600) end
  local year, month, day = text:match("(%d%d%d%d)-(%d%d?)-(%d%d?)")
  local hour, minute = text:match("(%d%d?):(%d%d)")
  if not year and not hour then return end
  local at = os.date("*t", now)
  if year then at.year, at.month, at.day, at.hour, at.min = tonumber(year), tonumber(month), tonumber(day), 0, 0 end
  if hour then at.hour, at.min = tonumber(hour), tonumber(minute) end
  at.sec, at.isdst = 0, nil
  return os.time(at)
end

-- Orders ----------------------------------------------------------------------

-- "100" or "$100" is dollars, "0.5 btc" a size, and "@ 60000" a price to wait for.
local function parse_amount(text, base)
  local amount, unit, limit = text:match("^%s*%$?%s*([%d%.]+)%s*(%a*)%s*(.-)%s*$")
  if not tonumber(amount) then return end
  if limit ~= "" then
    limit = limit:match("^@%s*%$?([%d%.]+)$")
    if not tonumber(limit) then return end
  else
    limit = nil
  end
  if unit == "" or unit:lower() == "usd" then return { usd = amount, limit = limit } end
  if unit:lower() == base:lower() then return { size = amount, limit = limit } end
end

local function money(mode) return mode == "live" and "REAL MONEY" or mode == "test" and "test system" or "paper" end

-- A bare name is a Hyperliquid perpetual.
local function split_market(market)
  local venue, symbol = market:match("^(%a+):(.+)$")
  return venue or "hyperliquid", symbol or market, (symbol or market):match("^[^-]+")
end

-- The accounts that can trade on a venue: names, and accounts by name.
local function accounts_for(venue)
  local listed, err = ask{ op = "accounts" }
  if not listed then return nil, err end
  local names, by_name = {}, {}
  for _, account in ipairs(listed.accounts) do
    if account.venue == venue then names[#names + 1], by_name[account.name] = account.name, account end
  end
  if #names == 0 then return nil, "no account: opentrade account add paper --venue " .. venue end
  return names, by_name
end

local function describe(order, ticket)
  local _, _, base = split_market(order.market)
  return string.format("[%s] %s %s %s for $%s, %s %s", money(ticket.mode), order.side, ticket.size, base,
    commas(ticket.value), ticket.rests and "waiting at" or "at about", commas(ticket.price))
end

-- Shows what an order would do now, and places it only if the person types yes.
-- Returns the placed order, or nil and what happened instead.
local function confirm(pane, order)
  local preview, refused = ask{ op = "preview", order = order }
  if not preview then warn_user(refused) return nil, refused end
  local sure = pane:input{ title = describe(order, preview.ticket) .. ". Type yes" }
  if type(sure) ~= "string" or sure:lower() ~= "yes" then
    warn_user("nothing was ordered")
    return nil, "declined"
  end
  local placed, failed = ask{ op = "place", order = order }
  if failed == "no answer" or failed == "not connected" then failed = "no answer: check the account before trying again" end
  if placed then
    local o = placed.order
    local _, _, base = split_market(order.market)
    warn_user(string.format("%s %s: %s, %s of %s filled%s", order.side, base, o.status, o.filled, o.size,
      type(o.average) == "string" and " at " .. commas(o.average) or ""))
  else
    warn_user(failed)
  end
  send{ op = "account", name = order.account }
  return placed and placed.order, failed
end

-- `at` is a price to offer as the limit.
local function trade(side, at)
  return function(pane)
    local view = view_of(pane)
    if not view or view.kind == "watchlist" or view.kind == "news" then return end
    local market = view.markets[1]
    local venue, symbol, base = split_market(market)
    local names, by_name = accounts_for(venue)
    if not names then return warn_user(by_name) end
    local name = names[1]
    if #names > 1 then name = pane:input{ title = "Account: " .. table.concat(names, ", ") } end
    if type(name) ~= "string" or name == "" then return end
    if not by_name[name] then return warn_user("no " .. venue .. " account called " .. name) end

    local answer = pane:input{ title = side .. " " .. symbol .. " on " .. name .. ": 100, 0.5 " .. base:lower() .. " or 100 @ price",
      text = at and "100 @ " .. at or nil }
    if type(answer) ~= "string" or answer == "" then return end
    local order = parse_amount(answer, base)
    if not order then return warn_user("didn't understand " .. answer) end
    order.account, order.market, order.side = name, market, side
    confirm(pane, order)
  end
end

-- An agent's suggestion waits in `pane.proposal` until the person answers it.
local function waiting(pane) return pane.proposal and pane.proposal.status == "waiting" and pane.proposal end

local function propose(pane, args)
  local view = view_of(pane)
  if not view or view.kind == "watchlist" or view.kind == "news" then return nil, "this pane doesn't show one market" end
  if args.side ~= "buy" and args.side ~= "sell" then return nil, "side must be buy or sell" end
  if waiting(pane) then return nil, "another suggestion is still waiting for an answer" end
  local market = view.markets[1]
  local venue, _, base = split_market(market)
  local order = parse_amount(args.amount, base)
  if not order then return nil, 'amount must look like "100", "0.5 ' .. base:lower() .. '" or "100 @ 60000"' end
  local names, by_name = accounts_for(venue)
  if not names then return nil, by_name end
  local name = args.account or #names == 1 and names[1]
  if not name then return nil, "say which account: " .. table.concat(names, ", ") end
  if not by_name[name] then return nil, "no " .. venue .. " account called " .. name end
  order.account, order.market, order.side = name, market, args.side
  local preview, refused = ask{ op = "preview", order = order }
  if not preview then return nil, refused end
  -- Looking the order up took a moment, in which another may have come in.
  if waiting(pane) then return nil, "another suggestion is still waiting for an answer" end
  local text = describe(order, preview.ticket)
  pane.proposal = { status = "waiting", order = order, text = text }
  pane:redraw()
  return { status = "waiting", order = text }
end

local function answer_proposal(yes)
  return function(pane)
    local proposal = waiting(pane)
    if not proposal then return end
    if yes then
      proposal.status = "reviewing"
      local placed, why = confirm(pane, proposal.order)
      proposal.status, proposal.id = placed and placed.status or why, placed and placed.id
    else
      proposal.status = "declined"
    end
    pane:redraw()
  end
end

local function dollars(text)
  local n = tonumber(text)
  return n and "$" .. fixed(n, n % 1 == 0 and 0 or 2) or "–"
end

-- Cash to the cent, and anything else to no more digits than are of use.
local function amount_text(text, asset)
  local n = tonumber(text)
  if not n then return "–" end
  if asset:match("^USD") then return fixed(n, 2) end
  return #(text:match("%.(%d+)") or "") > 8 and fixed(n, 8) or commas(text)
end

local function draw_account(pane, body)
  local name = pane.state.account
  local look = looks[name]
  if not look then return body:print(1, 1, bold(name or "No account"), "  ", dim(name and "loading…" or "press a to choose one")) end
  local a, y, width = look.account, 1, body.width
  local pad = rex.text.pad
  local function line(...) if y <= body.height then body:print(1, y, ...) end y = y + 1 end
  local function heading(text) y = y + 1 line(dim(text .. " " .. string.rep("─", max(0, min(width, 72) - #text - 1)))) end
  line(bold(a.name), dim("  " .. a.venue .. "  "), (a.mode == "live" and warn or dim)(money(a.mode)))

  -- How much of the day's limit is gone.
  local used, limit = tonumber(a.used_today) or 0, tonumber(a.max_day) or 0
  local share = limit > 0 and min(1, used / limit) or 0
  local filled = round(share * 20)
  line(dim("today  "), (share >= 0.8 and warn or up)(string.rep("━", filled)), grid(string.rep("━", 20 - filled)),
    "  " .. dollars(a.used_today), dim(" of " .. dollars(a.max_day) .. ", " .. dollars(a.max_order) .. " per order"))

  heading("balances")
  if #look.balances == 0 then line(dim("nothing here yet")) end
  for _, b in ipairs(look.balances) do
    line(bold(pad(b.asset, 8)), pad(amount_text(b.free, b.asset), 16), tonumber(b.held) > 0 and dim(amount_text(b.held, b.asset) .. " held by orders") or "")
  end

  local positions = look.positions or {}
  if a.venue == "hyperliquid" or #positions > 0 then
    heading("positions")
    if #positions == 0 then line(dim("none: press b or s in a chart to open one")) end
    for _, p in ipairs(positions) do
      local size, pnl = tonumber(p.size), tonumber(p.pnl)
      line((size > 0 and up_bold or down_bold)(pad(size > 0 and "long" or "short", 8)),
        pad(commas((p.size:gsub("^-", ""))) .. " " .. p.market, 16), dim("from "), pad(fixed(tonumber(p.entry), decimals_for(tonumber(p.entry))), 12),
        pnl and (pnl >= 0 and up or down)(string.format("%+.2f", pnl)) or "",
        type(p.liquidation) == "string" and dim("  liquidated at " .. commas(p.liquidation)) or "")
    end
  end

  heading("open orders")
  if #look.orders == 0 then return line(dim("none")) end
  pane.pick = max(1, min(#look.orders, pane.pick or 1))
  for i = max(1, pane.pick - max(0, body.height - y)), #look.orders do
    if y > body.height then return end
    local o = look.orders[i]
    pane.rows[y] = i
    line(i == pane.pick and bold("› ") or "  ", (o.side == "buy" and up or down)(pad(o.side, 6)),
      pad(o.size .. " " .. o.market:match("[^:]+$"), 16), dim("at   "), pad(commas(o.price), 12), dim(o.filled .. " filled"))
  end
end

local HELP = {
  { "m", "change market" }, { "[ ]", "shorter or longer candles" }, { "+ -", "zoom (also ↑ ↓)" },
  { "← →", "crosshair by candle, scrolling past the edge" }, { "↑ ↓", "crosshair by price" },
  { "pgup pgdn", "scroll back and forward (also shift ← →)" }, { "end", "back to live" },
  { "t", "go to a time: 14:30, 2026-12-01, 3d, 12h" },
  { "i", "indicators: ema:20 sma:50 bb:20 vwap vp rsi:14 macd" }, { "c", "compare with other markets" },
  { "l", "add or remove a level at the crosshair" }, { "g", "order book price step" },
  { "b s", "buy or sell" }, { "y n", "review or dismiss an agent's order" }, { "v", "pick another view" }, { "esc", "put the crosshair away" },
  { "mouse", "click: crosshair, or an order at a book price" }, { "", "drag: scroll · wheel: zoom" },
}

-- Mouse -----------------------------------------------------------------------

-- Rex reports the mouse only while a button is down, so nothing happens on hover.
local function view_mouse(pane, event)
  local view, entry = chart_of(pane)
  if event.kind == "wheel" then
    if not event.dy or event.dy == 0 then return end
    if view then
      step_zoom(event.dy < 0 and 1 or -1)(pane)
    else
      pane.pick = (pane.pick or 1) + (event.dy < 0 and -1 or 1)
      pane:redraw()
    end
    return
  elseif event.button ~= "left" then
    return
  end

  if event.kind == "press" then
    pane.drag = nil
    local chosen = pane.rows and pane.rows[event.y]
    if chosen then
      pane.pick = chosen
      if not view_of(pane) then attach(pane, sorted_ids()[chosen]) end
      return pane:redraw()
    end
    local ladder = pane.ladder
    if view_of(pane) and ladder and event.x > ladder.left and event.x <= ladder.right and ladder[event.y] then
      -- Joins the queue at that price: buying among the bids, selling among the asks.
      return trade(ladder[event.y].side, ladder[event.y].price)(pane)
    end
    local plot = pane.plot
    if entry and #entry.list > 0 and plot and event.y > 3 and event.x <= plot.width then
      pane.drag = { x = event.x, last = plot.last }
    end
    return
  end

  -- A chart is drawn from the fourth row, below the headings.
  local drag, plot = pane.drag, pane.plot
  if not drag or not plot or not entry or #entry.list == 0 then return end
  local items = grouped(entry, zoom_of(pane).size)
  if event.kind == "move" and event.x ~= drag.x or drag.moved then
    drag.moved = true
    local right = max(1, min(#items, drag.last - round((event.x - drag.x) / plot.step)))
    pane.cursor, pane.cursor_p = nil, nil
    pane.right_t = right < #items and items[right].t or nil
    load_if_near_start(pane, view, entry, items, right)
  elseif event.kind == "release" then
    local at = plot.last - round((plot.width - plot.reach - event.x) / plot.step)
    if at >= plot.first and at <= plot.last and items[at] then
      pane.cursor = items[at].t
      pane.cursor_p = event.y - 3 <= plot.height and plot.high - (event.y - 3.5) * pane.row_value or nil
    end
  end
  if event.kind == "release" then pane.drag = nil end
  pane:redraw()
end

-- Methods ---------------------------------------------------------------------

-- What a pane shows, for `rex block call`.
local function report(pane)
  local view = view_of(pane)
  if not view then return nil, problem or "this pane shows no view" end
  local data = markets[view.markets[1]]
  local proposal = pane.proposal
  return {
    view = view.id, kind = view.kind, markets = view.markets, interval = view.interval, indicators = view.indicators, compare = view.compare,
    price = data and data.mid, status = data and status_of(data) or "connecting",
    suggestion = proposal and { status = proposal.status, order = proposal.text, id = proposal.id } or nil,
  }
end

local function same(a, b)
  return type(a) == "table" and table.concat(a, " ") == table.concat(b, " ") or a == b
end

-- Changes the view and waits to hear that it happened.
local function set_view(pane, args)
  local view = view_of(pane)
  if not view then return nil, problem or "this pane shows no view" end
  local list = view.kind == "watchlist" or view.kind == "news"
  local fields = {}
  if args.market then
    local names = words(args.market)
    if #names == 0 or not list and #names > 1 then return nil, list and "name at least one market" or "name one market" end
    fields.markets = names
    if not list and names[1] ~= view.markets[1] then fields.levels = rex.json.array{} end
  end
  fields.interval = args.interval
  if args.indicators then fields.indicators = rex.json.array(words(args.indicators:lower())) end
  if args.compare then fields.compare = rex.json.array(words(args.compare)) end
  local before, give_up = views_version, rex.time.monotonic() + 5
  if not connection then return nil, "not connected" end
  last_error = nil
  change(view, fields)
  while views_version == before and not last_error and connection and rex.time.monotonic() < give_up do rex.sleep(0.05) end
  if last_error then return nil, last_error end
  local now = view_of(pane) or {}
  for name, value in pairs(fields) do
    if name ~= "levels" and not same(value, now[name] or {}) then return nil, "the view did not change" end
  end
  if fields.markets then pane.cursor, pane.cursor_p, pane.right_t = nil, nil, nil end
  pane:redraw()
  return report(pane)
end


local function keep_connected()
  if supervising then return end
  supervising = true
  rex.after(0.01, supervise)
end

local function close(pane)
  panes[pane.id] = nil
  if next(panes) then send_open() elseif connection then connection:kill() end
end

rex.block_type{
  name        = "dev.opentrade.view",
  title       = "OpenTrade View",
  description = "A chart, market, depth or watchlist view from the local OpenTrade daemon.",
  options     = { view = "string?" },

  create = function(pane)
    panes[pane.id] = pane
    attach(pane, pane.state.view or pane.options.view)
    -- Ages and countdowns move even when no data does.
    pane:every(5, function() pane:redraw() end)
    keep_connected()
  end,

  close = close,

  on = { mouse = view_mouse },

  -- For agents and scripts: rex block call -b BLOCK set '{"market":"ETH"}'
  methods = {
    get = { description = "What the pane shows, the price, and what became of a suggested order.", run = report },
    set = {
      description = "Changes what the pane shows. Lists are separated by spaces; an empty one clears it.",
      args = { market = "string?", interval = "string?", indicators = "string?", compare = "string?" },
      run = set_view,
    },
    suggest_order = {
      description = 'Suggests an order in the pane\'s market, which is placed only if the person there accepts it. `amount` is "100" dollars, "0.5 btc", or "100 @ 60000" to wait for a price.',
      args = { side = "string", amount = "string", account = "string?" },
      run = propose,
    },
  },

  keys = {
    y = answer_proposal(true), n = answer_proposal(false),
    m = function(pane)
      local view = view_of(pane)
      if not view then return end
      local names = words(pane:input{ title = (view.kind == "watchlist" or view.kind == "news") and "Markets" or "Market" })
      if #names == 0 then return end
      pane.cursor, pane.cursor_p, pane.right_t = nil, nil, nil
      local one = view.kind ~= "watchlist" and view.kind ~= "news"
      -- Levels are prices in the old market, so they don't carry over.
      change(view, { markets = one and { names[1] } or names, levels = one and names[1] ~= view.markets[1] and rex.json.array{} or nil })
    end,
    i = function(pane)
      local view = chart_of(pane)
      if not view then return end
      local answer = pane:input{ title = "Indicators (now: " .. table.concat(view.indicators, " ") .. ")" }
      if type(answer) == "string" then change(view, { indicators = rex.json.array(words(answer:lower())) }) end
    end,
    c = function(pane)
      local view = chart_of(pane)
      if not view then return end
      local answer = pane:input{ title = "Compare with" }
      if type(answer) == "string" then change(view, { compare = rex.json.array(words(answer)) }) end
    end,
    t = function(pane)
      local view, entry = chart_of(pane)
      if not entry or #entry.list == 0 then return end
      local answer = pane:input{ title = "Go to time" }
      local at = type(answer) == "string" and parse_time(answer)
      if not at then return end
      pane.cursor, pane.cursor_p, pane.right_t = at * 1000, nil, at * 1000
      load_history(view, entry, at * 1000 - 2 * (pane.visible or 100) * zoom_of(pane).size * MINUTES[view.interval] * 60000)
      pane:redraw()
    end,
    l = function(pane)
      local view, entry = chart_of(pane)
      if not entry or not pane.cursor then return end
      local at = pane.cursor_p or entry.list[index_at(entry.list, pane.cursor)].c
      local levels, removed = {}, false
      for _, level in ipairs(view.levels) do
        if math.abs(tonumber(level.price) - at) <= (pane.row_value or 0) / 2 then removed = true else levels[#levels + 1] = level end
      end
      if not removed then
        levels[#levels + 1] = { price = string.format("%." .. decimals_for(at) .. "f", at), label = "" }
      end
      change(view, { levels = rex.json.array(levels) })
    end,
    v = function(pane) attach(pane, nil) end,
    b = trade("buy"), s = trade("sell"),
    g = step_through("grouping", { 1, 2, 5, 10, 100, 1000 }, 1, true),
    ["["] = step_through("interval", INTERVALS, -1), ["]"] = step_through("interval", INTERVALS, 1),
    ["-"] = step_zoom(-1), ["+"] = step_zoom(1), ["="] = step_zoom(1),
    left = step_cursor(-1), right = step_cursor(1), up = vertical(1), down = vertical(-1),
    page_up = pan(-0.75), page_down = pan(0.75), ["shift+left"] = pan(-0.25), ["shift+right"] = pan(0.25),
    ["end"] = function(pane) pane.cursor, pane.cursor_p, pane.right_t = nil, nil, nil pane:redraw() end,
    esc = function(pane) pane.cursor, pane.cursor_p, pane.help = nil, nil, nil pane:redraw() end,
    h = function(pane) pane.help = not pane.help pane:redraw() end,
    o = function(pane)
      local view = view_of(pane)
      local story = view and view.kind == "news" and stories_of(view)[pane.pick or 1]
      -- The address comes from a feed: only ever a web page, never a shell.
      if story and story.url:match("^https?://") then rex.exec{ "/usr/bin/open", story.url } end
    end,
    enter = function(pane)
      local view, ids = view_of(pane), sorted_ids()
      if view and view.kind == "news" then
        if stories_of(view)[pane.pick or 1] then quick_look(pane) end
        return
      end
      if not view and #ids > 0 then attach(pane, ids[max(1, min(#ids, pane.pick or 1))]) end
    end,
  },

  draw = function(pane, frame)
    local body, footer = frame:cut_bottom(1)
    local view = view_of(pane)
    pane.rows, pane.ladder, pane.plot = {}, nil, nil
    if problem then
      body:print(1, 1, bold(pane.state.view or "OpenTrade"), "  ", down("✕ " .. problem))
      return
    elseif not views then
      body:print(1, 1, dim("connecting…"))
      return
    elseif notice and rex.time.monotonic() < notice_until then
      footer:print(1, 1, warn("▲ " .. notice))
    elseif waiting(pane) then
      footer:print(1, 1, cross_tag(" agent suggests "), " " .. pane.proposal.text .. "  ", bold("y"), dim(" review  "), bold("n"), dim(" dismiss"))
    elseif not view then
      footer:hints{ { key = "↑↓", label = "choose" }, { key = "enter", label = "open" } }
    elseif view.kind == "candles" or view.kind == "market" then
      footer:hints{ { key = "m", label = "market" }, { key = "[ ]", label = "interval" }, { key = "+ -", label = "zoom" },
        { key = "← →", label = "crosshair" }, { key = "i", label = "indicators" }, { key = "b s", label = "buy, sell" }, { key = "h", label = "all keys" } }
    elseif view.kind == "news" then
      footer:hints{ { key = "↑↓", label = "choose" }, { key = "enter", label = "preview" }, { key = "o", label = "open in browser" }, { key = "m", label = "markets" }, { key = "v", label = "views" } }
    elseif view.kind == "watchlist" then
      footer:hints{ { key = "m", label = "markets" }, { key = "[ ]", label = "interval" }, { key = "v", label = "views" } }
    else
      footer:hints{ { key = "m", label = "market" }, { key = "g", label = "price step" }, { key = "v", label = "views" } }
    end
    if pane.help then
      body:print(1, 1, bold("Keys"))
      for i, line in ipairs(HELP) do body:print(1, i + 2, bold(rex.text.pad(line[1], 11)), dim(line[2])) end
      return
    end
    if not view then return draw_picker(pane, body) end
    if view.kind == "watchlist" then return draw_watchlist_view(pane, body, view) end
    if view.kind == "news" then return draw_news_view(pane, body, view) end
    local data = markets[view.markets[1]]
    if not data or type(data.mid) ~= "string" then
      local status = data and STATUS[data.status] or STATUS.connecting
      return body:print(1, 1, bold(view.markets[1]), "  ", status[1](status[2]))
    end
    DRAW[view.kind](pane, body, view, data)
  end,
}

local function show_account(pane, name)
  pane.state.account, pane.pick = name, 1
  pane:set_title(name or "Account")
  if name then send{ op = "account", name = name } end
  pane:redraw()
end

rex.block_type{
  name        = "dev.opentrade.account",
  title       = "OpenTrade Account",
  description = "Balances and open orders of one exchange account.",
  options     = { account = "string?" },

  create = function(pane)
    panes[pane.id] = pane
    show_account(pane, pane.state.account or pane.options.account)
    pane:every(5, function() if pane.state.account then send{ op = "account", name = pane.state.account } end end)
    keep_connected()
  end,

  close = close,

  on = {
    mouse = function(pane, event)
      if event.kind == "wheel" and event.dy and event.dy ~= 0 then
        pane.pick = (pane.pick or 1) + (event.dy < 0 and -1 or 1)
      elseif event.kind == "press" and event.button == "left" and pane.rows and pane.rows[event.y] then
        pane.pick = pane.rows[event.y]
      else
        return
      end
      pane:redraw()
    end,
  },

  methods = {
    get = {
      description = "The account's limits, balances, positions and open orders.",
      run = function(pane)
        local look = looks[pane.state.account]
        if not look then return nil, problem or "no account is showing yet" end
        return { account = look.account, balances = look.balances, positions = look.positions, orders = look.orders }
      end,
    },
  },

  keys = {
    a = function(pane)
      local listed, err = ask{ op = "accounts" }
      if not listed then return warn_user(err) end
      local names = {}
      for i, account in ipairs(listed.accounts) do names[i] = account.name end
      if #names == 0 then return warn_user("no accounts yet: opentrade account add paper --venue coinbase") end
      local name = #names == 1 and names[1] or pane:input{ title = "Account: " .. table.concat(names, ", ") }
      if type(name) == "string" and name ~= "" then show_account(pane, name) end
    end,
    x = function(pane)
      local look = looks[pane.state.account]
      local order = look and look.orders[pane.pick or 1]
      if not order then return end
      local sure = pane:input{ title = string.format("Cancel %s %s %s @ %s? Type yes", order.side, order.size, order.market, order.price) }
      if type(sure) ~= "string" or sure:lower() ~= "yes" then return end
      local _, err = ask{ op = "cancel", account = look.account.name, id = order.id }
      warn_user(err or "cancelled")
      send{ op = "account", name = look.account.name }
    end,
    up = function(pane) pane.pick = (pane.pick or 1) - 1 pane:redraw() end,
    down = function(pane) pane.pick = (pane.pick or 1) + 1 pane:redraw() end,
  },

  draw = function(pane, frame)
    local body, footer = frame:cut_bottom(1)
    pane.rows = {}
    if problem then return body:print(1, 1, down("✕ " .. problem)) end
    if notice and rex.time.monotonic() < notice_until then
      footer:print(1, 1, warn("▲ " .. notice))
    else
      footer:hints{ { key = "a", label = "account" }, { key = "↑↓", label = "choose" }, { key = "x", label = "cancel order" } }
    end
    draw_account(pane, body)
  end,
}

require("opentrade.trollbox")(function(market)
  local data = markets[market]
  return data and status_of(data) == "live" and tonumber(data.mid) or nil
end)
