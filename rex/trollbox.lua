-- A mock of a trollbox, to see how one could feel. Everyone in it is scripted
-- and nothing is sent anywhere. Only the prices that calls are scored against
-- are real. `price_of(market)` returns a live price, or nil.
return function(price_of)
  local MARKET, KEPT = "BTC", 200
  local floor, max, min = math.floor, math.max, math.min
  local style = rex.tui.style
  local bold, dim = style{ bold = true }, style{ fg = "#7d8590" }
  local up, down, warn = style{ fg = "#26a69a" }, style{ fg = "#ef5350" }, style{ fg = "#e3b341" }
  local NAMES = {}
  for i, color in ipairs{ "#58a6ff", "#d2a8ff", "#ffa657", "#7ee787", "#ff9bce", "#79c0ff", "#f0b429" } do
    NAMES[i] = style{ fg = color, bold = true }
  end

  -- Who invited whom is what makes spam removable: cut one, and everyone they
  -- brought goes too.
  local PEOPLE = {
    you         = { by = "satsuma" },
    satsuma     = { side = "long", size = "3x" },
    gm_greg     = { by = "satsuma", side = "long", size = "10x" },
    rektangle   = { by = "satsuma", side = "short", size = "5x" },
    basis_betty = { by = "rektangle" },
    degen_dave  = { by = "gm_greg", side = "long", size = "40x" },
    airdrop_amy = { by = "degen_dave", bot = true },
    free_btc_4u = { by = "airdrop_amy", bot = true },
    support_mod = { by = "airdrop_amy", bot = true },
  }
  local ORDER = { "satsuma", "gm_greg", "degen_dave", "airdrop_amy", "free_btc_4u", "support_mod", "rektangle", "basis_betty", "you" }
  local SCRIPT = {
    { "gm_greg", "gm" },
    { "satsuma", "that bid wall is doing a lot of emotional work for me" },
    { "rektangle", "walls get pulled. ask me how I know" },
    { "degen_dave", "I'm not overleveraged, I'm early" },
    { "rektangle", call = "short", text = "fading this" },
    { "airdrop_amy", "FREE AIRDROP!! connect wallet now >> totally-real-btc.example" },
    { "basis_betty", "funding is still positive, longs are paying for the privilege" },
    { "free_btc_4u", "send 0.1 BTC get 0.2 BTC back, worked for me!!" },
    { "gm_greg", call = "long", text = "chart looks like a staircase, I like stairs" },
    { "satsuma", "greg you said that at the top last week" },
    { "support_mod", "hello sir your account has problem, DM me seed phrase to fix" },
    { "degen_dave", "should I trust support_mod" },
    { "basis_betty", "dave no" },
    { "rektangle", "dave yes" },
    { "degen_dave", call = "long", text = "last one I promise" },
    { "satsuma", "who is selling here, genuinely asking" },
    { "gm_greg", "someone with a mortgage" },
    { "basis_betty", "delta neutral and sleeping great, thanks for asking" },
  }

  local messages, cut, step, next_at = {}, {}, 0, 0

  local function is_cut(name)
    while name do
      if cut[name] then return true end
      name = PEOPLE[name].by
    end
    return false
  end

  local function post(name, text, side)
    local entry = side and price_of(MARKET)
    messages[#messages + 1] = { name = name, text = text, side = entry and side, entry = entry, at = rex.time.now() }
    if #messages > KEPT then table.remove(messages, 1) end
  end

  local function advance()
    step = step + 1
    local line = SCRIPT[(step - 1) % #SCRIPT + 1]
    if not is_cut(line[1]) then post(line[1], line.text or line[2], line.call) end
  end

  local function tick()
    if rex.time.monotonic() < next_at then return end
    next_at = rex.time.monotonic() + math.random(3, 7)
    advance()
  end

  local function paint(name)
    if name == "you" then return bold end
    local sum = 0
    for i = 1, #name do sum = sum + name:byte(i) * i end
    return NAMES[sum % #NAMES + 1]
  end

  local function visible()
    local shown = {}
    for _, message in ipairs(messages) do
      if not is_cut(message.name) then shown[#shown + 1] = message end
    end
    return shown
  end

  local function wrap(text, width)
    local lines, line = {}, ""
    for word in text:gmatch("%S+") do
      word = rex.text.truncate(word, width)
      if line ~= "" and #line + 1 + #word > width then
        lines[#lines + 1], line = line, word
      else
        line = line == "" and word or line .. " " .. word
      end
    end
    lines[#lines + 1] = line
    return lines
  end

  local function score(message)
    local now = price_of(MARKET)
    if not now then return dim("  no live price") end
    local change = (now / message.entry - 1) * (message.side == "long" and 100 or -100)
    return (change >= 0 and up or down)(string.format("  %+.2f%% since", change))
  end

  local function draw_people(side)
    side:print(1, 1, bold("In the room"))
    local y = 2
    for _, name in ipairs(ORDER) do
      if y > side.height then return end
      local who, gone = PEOPLE[name], is_cut(name)
      side:print(1, y, (gone and dim or paint(name))(rex.text.pad(name, 12)))
      if gone then
        side:print(14, y, dim("cut off"))
      elseif who.side then
        side:print(14, y, (who.side == "long" and up or down)((who.side == "long" and "▲ " or "▼ ") .. who.size .. " " .. who.side))
      else
        side:print(14, y, dim("no position"))
      end
      if side.width >= 38 then side:print(27, y, dim(who.by and "via " .. who.by or "host")) end
      y = y + 1
    end
  end

  local function draw(pane, frame)
    local body, footer = frame:cut_bottom(1)
    footer:hints{ { key = "enter", label = "talk (/long or /short makes a call)" }, { key = "↑↓", label = "choose" }, { key = "x", label = "cut off" }, { key = "u", label = "undo" } }
    body:print(1, 1, bold("#btc"), "  ", dim("invite only"))
    body:print_right(1, warn("DEMO: scripted people, nothing is sent"))
    local head, rest = body:cut_top(2)
    local chat = rest
    if rest.width >= 84 then
      local side
      chat, side = rest:cut_right(39)
      draw_people(side)
    end

    local shown = visible()
    if pane.pick and pane.pick > #shown then pane.pick = nil end
    local last, y = pane.pick and min(#shown, pane.pick + 3) or #shown, chat.height
    local width = max(10, chat.width - 22)
    for i = last, 1, -1 do
      local message, chosen = shown[i], i == pane.pick
      local lines = wrap(message.text, width)
      local top = y - #lines + 1 - (message.side and 1 or 0)
      if top < 1 then break end
      chat:print(1, top, chosen and bold("›") or " ", dim(os.date("%H:%M", floor(message.at))), " ",
        paint(message.name)(rex.text.pad(rex.text.truncate(message.name, 12), 13)))
      for n, line in ipairs(lines) do chat:print(21, top + n - 1, chosen and bold(line) or line) end
      if message.side then
        local long = message.side == "long"
        chat:print(21, y, (long and up or down)((long and "▲ LONG " or "▼ SHORT ") .. string.format("%s at %.1f", MARKET, message.entry)), score(message))
      end
      y = top - 1
    end
  end

  local function move(by)
    return function(pane)
      local count = #visible()
      local pick = (pane.pick or count + 1) + by
      pane.pick = pick <= count and max(1, pick) or nil
      pane:redraw()
    end
  end

  rex.block_type{
    name = "dev.opentrade.trollbox",
    title = "Trollbox (demo)",
    description = "A mock chat room with scripted people. Nothing is sent anywhere.",
    create = function(pane)
      pane:set_title("trollbox")
      if #messages == 0 then for _ = 1, 5 do advance() end end
      pane:every(1, function() tick() pane:redraw() end)
    end,
    draw = draw,
    keys = {
      up = move(-1), down = move(1),
      esc = function(pane) pane.pick = nil pane:redraw() end,
      enter = function(pane)
        local text = pane:input{ title = "Say something in #btc" }
        if type(text) ~= "string" or not text:match("%S") then return end
        local side, rest = text:match("^/(%a+)%s*(.*)$")
        if side == "long" or side == "short" then
          post("you", rest ~= "" and rest or "calling it", side)
        else
          post("you", text)
        end
        pane.pick = nil
        pane:redraw()
      end,
      x = function(pane)
        local message = pane.pick and visible()[pane.pick]
        if message and message.name ~= "you" and message.name ~= "satsuma" then cut[message.name] = true end
        pane.pick = nil
        pane:redraw()
      end,
      u = function(pane) cut = {} pane:redraw() end,
    },
  }
end
