-- Olo's skill for agents on a Rex host: one command of the Olo desktop
-- (`olo open|op|screen|forward|send|sync|notify|clipboard …`, beside this file), asked
-- through Rex and answered here as if it had run here. It is `rex do`
-- underneath, and saves an agent the three things that took a loop or
-- a guess by hand: which connected Olo desktop has this session,
-- a command that takes longer
-- than Rex waits (waited for), and a picture the command made (a file
-- of the desktop: fetched whole and written here, its path here put
-- in the output where the desktop's stood).
local function fail(msg, code)
  io.stderr:write("olo: " .. msg .. "\n")
  os.exit(code or 1)
end

local cmd = os.getenv("OLO_BRIDGE_CMD") or ""
local args = {}
for i = 1, tonumber(os.getenv("OLO_BRIDGE_ARGC") or "0") do
  args[i] = os.getenv("OLO_BRIDGE_ARG_" .. i) or ""
end
-- A path as the command here meant it: from where it was run.
local function here_path(p)
  if p:sub(1, 1) == "/" then return p end
  return (os.getenv("PWD") or ".") .. "/" .. p
end
-- Format structured Rex errors cleanly instead of `table: 0x...`.
local function fmt_err(why)
  if type(why) == "table" then
    if rex and rex.json and rex.json.encode then
      local ok, enc = pcall(rex.json.encode, why)
      if ok and type(enc) == "string" then return enc end
    end
    if why.message then return tostring(why.message) end
  end
  return tostring(why)
end
-- Rex's Lua 5.1 encodes an empty table as JSON `{}`, not `[]`, which fails
-- array schemas (`"args" must be array, not object`). Omit `args` when empty;
-- every Olo bridge action treats an omitted `args` field as an empty list.
local function opt_args(t)
  if #t > 0 then return t end
  return nil
end
local function named(id)
  if type(id) == "string" and id ~= "" then return id end
end

-- Rex supplies the full IDs for explicit -s, -b and -C targets. A block
-- inherited from the shell must match the whole ID, never a label.
local session = named(rex.session_id) or named(os.getenv("OLO_BRIDGE_SESSION")) or named(os.getenv("REX_SESSION"))
local block = named(rex.block_id) or named(os.getenv("OLO_BRIDGE_BLOCK")) or named(os.getenv("REX_BLOCK"))
local wanted = named(rex.client_id) or named(os.getenv("OLO_BRIDGE_CLIENT")) or named(os.getenv("REX_CLIENT"))
local function resolve(kind, id)
  local found, why = rex.call("target.resolve", { kinds = {kind}, queries = {id} })
  if not found then fail("couldn't check the Rex " .. kind .. ": " .. fmt_err(why), 69) end
  local row = found.results and found.results[1]
  if row and row.status == "not_found" then return nil end
  local target = row and row.status == "resolved" and row.target
  if not target or target.kind ~= kind or not named(target.session_id) then
    fail("couldn't identify this Rex " .. kind .. ". Run the command in its original pane.", 69)
  end
  return target
end

if session and not named(rex.session_id) then
  local target = resolve("session", session)
  if not target or (target.session_id ~= session and (session:match("^session:") or target.label ~= session)) then
    fail("the selected Rex session is unavailable. Check REX_SESSION.", 69)
  end
  session = target.session_id
end
if block then
  local target = resolve("block", block)
  if target then
    if target.block_id ~= block then fail("REX_BLOCK needs the full Rex pane ID.", 69) end
    if session and session ~= target.session_id then
      fail("REX_SESSION and REX_BLOCK name different sessions. Run the command in its original pane.", 69)
    end
    session = target.session_id
  elseif not block:match("^block:[%w._~-]+$") or cmd == "ui" or cmd == "agent" then
    fail("this Rex pane is unavailable. Run the command from a live Rex pane.", 69)
  end
  -- A host request can still use a single attached desktop. Preserve
  -- the obsolete block for its child policy, without a guessed session.
end
local function desktop(c)
  return c.connection_state == "connected" and c.info and c.info.kind == "app"
    and c.info.name == "Olo Rex" and named(c.client_id)
    and (not wanted or c.client_id == wanted or (not named(rex.client_id) and not wanted:match("^client:") and c.info.label == wanted))
end

local function perform(client, name, with, timeout)
  return rex.call("client.perform", { client_id = client, action = name, args = with, session_id = session, block_id = block, timeout_ms = timeout or 30000 })
end

-- One desktop can have more than one client attached here, such as Olo Rex
-- Client and a personal OTalk app. Ask one of them, and none when two
-- desktops are attached.
-- `olo agent` and olo-op do the same with crates/rex-link/src/desktop.rs,
-- which has the reasons. crates/rex-link/tests/desktop.rs compares the two.
local function attached(list)
  local ids = {}
  for _, c in ipairs(list.clients or {}) do
    if desktop(c) then
      for _, sid in ipairs(c.session_ids or {}) do
        if named(sid) and (not session or sid == session) then
          ids[#ids + 1] = c.client_id
          break
        end
      end
    end
  end
  return ids
end

-- The account this server let a client in as.
local function account(who)
  if type(who) ~= "table" or not named(who.kind) then return nil end
  if type(who.uid) == "number" then return who.kind .. " " .. who.uid end
  if type(who.tags) == "table" and #who.tags > 0 then return nil end
  return named(who.user_id) and who.kind .. " " .. who.user_id
end

local function choose(ids)
  if #ids < 2 then return ids[1] end
  local ready = {}
  for _, id in ipairs(ids) do
    local ok, seen = pcall(rex.call, "client.inspect", { client_id = id })
    if not ok or type(seen) ~= "table" or type(seen.client) ~= "table" then return nil end
    if type(seen.actions) == "table" and #seen.actions > 0 then
      ready[#ready + 1] = { id = id, actions = seen.actions, account = account(seen.client.principal) }
    end
  end
  if #ready == 1 then return ready[1].id end
  local app, since, same
  for _, c in ipairs(ready) do
    local id, serving = nil, 0
    for _, action in ipairs(c.actions) do
      if action.name == "olo.desktop" and named(action.keywords) then
        local words = " " .. action.keywords
        id, serving = words:match(" desktop:(%S+)"), tonumber(words:match(" serving:(%d+)") or 0)
        break
      end
    end
    local whose = c.account and id and c.account .. " " .. id
    if not whose or (same and same ~= whose) then return nil end
    same = whose
    if not app or serving >= since then app, since = c.id, serving end
  end
  return app
end

if cmd == "ui" then
  local function usage()
    fail([[usage: olo ui open FILE.otalk [--mode panel|form|approval] [--asset assets/name.png=PATH ...]
       olo ui open FILE.otpanel
       olo ui update PANEL FILE.otalk [--asset assets/name.png=PATH ...]
       olo ui next PANEL [--wait]
       olo ui close PANEL]], 2)
  end
  local op, i = args[1], 2
  local request = { op = op }
  if op ~= "open" then
    if op ~= "update" and op ~= "next" and op ~= "close" then usage() end
    request.panel = args[i]
    if not request.panel or request.panel == "" then usage() end
    i = i + 1
  end
  local source, copy, assets, count = nil, nil, {}, 0
  if op == "open" and args[i] and args[i]:match("%.otpanel$") then
    copy = args[i]
    i = i + 1
  elseif op == "open" or op == "update" then
    source = args[i]
    if not source or not source:match("%.otalk$") then usage() end
    i = i + 1
    while i <= #args do
      local option, value = args[i], args[i + 1]
      if not value then usage() end
      if option == "--mode" and op == "open" and not request.mode then
        if value ~= "panel" and value ~= "form" and value ~= "approval" then usage() end
        request.mode = value
      elseif option == "--asset" then
        local name, path = value:match("^(assets/[a-zA-Z0-9_./%-]+)=(.+)$")
        if not name or #name > 240 or not name:lower():match("%.png$") or name:find("//", 1, true)
          or name:find("/%.") or name:find("%./") then usage() end
        local _, depth = name:gsub("/", "")
        if depth >= 6 then usage() end
        for used in pairs(assets) do
          if used:lower() == name:lower() then fail("give each panel picture a different name", 2) end
        end
        count = count + 1
        if count > 16 then fail("olo ui accepts up to 16 pictures", 2) end
        assets[name] = path
      else
        usage()
      end
      i = i + 2
    end
    if op == "open" and not request.mode then request.mode = "panel" end
  elseif op == "next" then
    request.wait = args[i] == "--wait"
    if request.wait then i = i + 1 end
  end
  if i <= #args then usage() end
  if not block or block == "" then fail("run olo ui inside a Rex pane", 69) end
  -- Encode in small groups. Large argument lists overflow Rex's Lua
  -- stack, and putting source bytes on a command line would expose them.
  local alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
  local pairs64 = {}
  local function encode64(bytes)
    if not pairs64[0] then
      for a = 1, 64 do
        for b = 1, 64 do
          pairs64[64 * (a - 1) + b - 1] = alphabet:sub(a, a) .. alphabet:sub(b, b)
        end
      end
    end
    local blocks = {}
    for start = 1, #bytes, 3072 do
      local bin = {}
      for pos = start, math.min(start + 3071, #bytes), 3 do
        local a, b, c = bytes:byte(pos, pos + 2)
        local left = pairs64[16 * a + math.floor((b or 0) / 16)]
        local right = pairs64[256 * ((b or 0) % 16) + (c or 0)]
        bin[#bin + 1] = left .. (c and right or b and right:sub(1, 1) .. "=" or "==")
      end
      blocks[#blocks + 1] = table.concat(bin)
    end
    return table.concat(blocks)
  end

  local function read(path, limit, kind)
    local f = io.open(here_path(path), "rb")
    if not f then fail("couldn't open the " .. kind) end
    local bytes = f:read(limit + 1)
    f:close()
    if not bytes or bytes == "" then fail("couldn't read the " .. kind) end
    if #bytes > limit then
      if copy then fail("an OTalk panel copy can hold up to 2 MiB", 2) end
      fail("olo ui accepts up to 128 KiB of source and 1 MiB of pictures", 2)
    end
    return bytes
  end
  if source then
    request.source = read(source, 128 * 1024, "OTalk file")
    if request.source:find("\000", 1, true) then fail("the OTalk file contains a zero byte", 2) end
    request.assets = {}
    local left = 1024 * 1024
    for name, path in pairs(assets) do
      local bytes = read(path, left, "picture")
      if bytes:sub(1, 8) ~= "\137PNG\r\n\026\n" then fail("olo ui needs a PNG picture", 2) end
      request.assets[name] = encode64(bytes)
      left = left - #bytes
    end
  end

  local encoded
  if copy then
    -- Preserve the saved values byte for byte. The only input file is
    -- the copy the caller named, even if it contains paths.
    encoded = read(copy, 2 * 1024 * 1024, "saved OTalk panel")
    local ok, saved = pcall(rex.json.decode, encoded)
    if not ok or type(saved) ~= "table" or saved.op ~= "open" or type(saved.source) ~= "string"
      or #saved.source > 128 * 1024 or (saved.assets ~= nil and type(saved.assets) ~= "table") then
      fail("the saved panel must contain an OTalk open request", 2)
    end
    local left = 1024 * 1024
    for _, data in pairs(saved.assets or {}) do
      count = count + 1
      if count > 16 or type(data) ~= "string" or #data % 4 ~= 0 then fail("invalid pictures in the saved panel", 2) end
      local padding = data:sub(-2) == "==" and 2 or data:sub(-1) == "=" and 1 or 0
      left = left - (#data / 4 * 3 - padding)
      if left < 0 then fail("the saved panel has more than 1 MiB of pictures", 2) end
    end
  else
    encoded = rex.json.encode(request)
  end
  if #encoded > 2 * 1024 * 1024 then fail("the encoded olo ui request exceeds 2 MiB", 2) end
  -- Only an OTalk client shows panels. Ask each with no user data, then
  -- keep the whole transfer and every wait with one client.
  local list = rex.call("client.list", { session_id = session })
  if not list then fail("couldn't list the clients in this Rex session", 69) end
  local able = {}
  for _, id in ipairs(attached(list)) do
    local r = perform(id, "olo.ui", { request = rex.json.encode({ op = "probe" }) }, 3000)
    if r and type(r.result) == "table" and r.result.ok == true then able[#able + 1] = id end
  end
  local app = choose(able)
  if #able > 1 and not app then fail("more than one OTalk client is showing this session", 69) end
  if not app then fail("open this session in Olo Rex Client (otalk) and check Control Rex windows and panes for this host", 69) end

  local function send(payload)
    local ok, reply = pcall(perform, app, "olo.ui", { request = payload })
    local r = ok and type(reply) == "table" and reply.result
    if type(r) ~= "table" or type(r.ok) ~= "boolean" then fail("the OTalk client didn't confirm the request", 75) end
    if not r.ok then
      local message = type(r.stderr) == "string" and r.stderr:match("^[^\r\n]+")
      fail(message or "the OTalk client declined the request")
    end
    return r
  end
  local r
  if #encoded > 192 * 1024 then
    local upload = send(rex.json.encode({ op = "begin", size = #encoded })).upload
    if type(upload) ~= "string" or upload == "" then fail("the OTalk client didn't start the upload", 75) end
    local chunk = 96 * 1024
    for offset = 0, #encoded - 1, chunk do
      local data = encode64(encoded:sub(offset + 1, offset + chunk))
      send(rex.json.encode({ op = "chunk", upload = upload, index = offset / chunk, data = data }))
    end
    r = send(rex.json.encode({ op = "commit", upload = upload }))
  elseif request.wait then
    -- A waiting CLI can be interrupted. Leave the answer in the
    -- panel until this process is awake to collect it.
    repeat
      r = send(encoded)
      if type(r.ready) ~= "boolean" then fail("the OTalk client didn't confirm the wait", 75) end
    until r.ready
    r = send(rex.json.encode({ op = "next", panel = request.panel }))
  else
    r = send(encoded)
  end

  -- UI replies carry one JSON line. Never consume file transfers or
  -- destination paths supplied by the client for another bridge command.
  local line = type(r.stdout) == "string" and r.stdout:match("^([^\r\n]+)\n?$")
  local ok, body = pcall(rex.json.decode, line or "")
  local valid = { open = {opened=true}, update = {updated=true}, close = {closed=true},
                  next = {empty=true, sent=true, approved=true, declined=true, closed=true} }
  if not ok or type(body) ~= "table" or not valid[op][body.status]
    or type(body.panel) ~= "string" or #body.panel ~= 32 or body.panel:find("[^0-9a-f]")
    or (op ~= "open" and body.panel ~= request.panel)
    or type(body.revision) ~= "number" or body.revision < 1 or body.revision % 1 ~= 0
    or (body.values ~= nil and type(body.values) ~= "table")
    or ((body.status == "sent" or body.status == "approved") ~= (body.values ~= nil)) then
    fail("the OTalk client returned an unexpected panel reply", 75)
  end
  if not io.write(line .. "\n") or not io.stdout:flush() then fail("couldn't print the olo ui reply") end
  os.exit(0)
end

local asked = ({
  open = function() return "olo.open", { target = args[1] or "" } end,
  op = function() return "olo.op", { args = opt_args(args) } end,
  screen = function() return "olo.screen", { args = opt_args(args) } end,
  forward = function() return "olo.forward", { args = opt_args(args) } end,
  -- (Paths as the command here meant them: whole, from where it was run.)
  send = function()
    local whole = {}
    for i, x in ipairs(args) do whole[i] = x:sub(1, 1) == "-" and x or ((x:sub(1, 1) == "/") and x or ((os.getenv("PWD") or ".") .. "/" .. x)) end
    return "olo.send", { args = opt_args(whole) }
  end,
  -- (Its folder made whole as `send`'s paths are; its words and `--exclude`
  -- patterns left as they are.)
  sync = function()
    local whole = {}
    local words = { ls = true, list = true, wait = true, stop = true, rm = true, conflicts = true }
    local skip_next = false
    for i, x in ipairs(args) do
      if skip_next then
        whole[i] = x
        skip_next = false
      elseif x == "--exclude" or x == "-x" then
        whole[i] = x
        skip_next = true
      elseif x:sub(1, 1) == "-" or (i == 1 and words[x]) or x:sub(1, 1) == "/" then
        whole[i] = x
      else
        whole[i] = (os.getenv("PWD") or ".") .. "/" .. x
      end
    end
    return "olo.sync", { args = opt_args(whole) }
  end,
  get = function() return "olo.get", { args = opt_args(args) } end,
  fetch = function() return "olo.get", { args = opt_args(args) } end,
  ls = function() return "olo.ls", { args = opt_args(args) } end,
  notify = function() return "olo.notify", { title = args[1] or "", body = args[2] or "" } end,
  clipboard = function() return "olo.clipboard.set", { text = args[1] or "" } end,
  paste = function() return "olo.clipboard.get", {} end,
  run = function() return "olo.run", { id = os.getenv("OLO_RUN_ID") or "", args = opt_args(args) } end,
  run_cancel = function() return "olo.run.cancel", { id = os.getenv("OLO_RUN_ID") or "" } end,
  agent = function()
    local sub = args[1] or ""
    local rest = {}
    local i = 2
    local passthrough = false
    while i <= #args do
      local x = args[i]
      if x == "--" then
        passthrough = true
        rest[#rest + 1] = x
      elseif not passthrough and (sub == "start" or sub == "spawn") and (x == "--prompt-file" or x:match("^%-%-prompt%-file=")) then
        local path = x:match("^%-%-prompt%-file=(.*)$")
        if not path then
          i = i + 1
          path = args[i]
        end
        if not path then fail("--prompt-file requires a file path", 2) end
        local f = io.open(here_path(path), "rb")
        if not f then fail("couldn't read prompt file " .. path, 1) end
        local body = f:read("*a") or ""
        f:close()
        rest[#rest + 1] = "--prompt"
        rest[#rest + 1] = body
      elseif not passthrough and (sub == "send" or sub == "input") and (x == "--file" or x:match("^%-%-file=")) then
        local path = x:match("^%-%-file=(.*)$")
        if not path then
          i = i + 1
          path = args[i]
        end
        if not path then fail("--file requires a file path", 2) end
        local f = io.open(here_path(path), "rb")
        if not f then fail("couldn't read send file " .. path, 1) end
        local body = f:read("*a") or ""
        f:close()
        rest[#rest + 1] = "--text"
        rest[#rest + 1] = body
        rest[#rest + 1] = "--paste"
      else
        rest[#rest + 1] = x
      end
      i = i + 1
    end
    local map = {
      start = "olo.agent.start",
      spawn = "olo.agent.start",
      list = "olo.agent.list",
      ls = "olo.agent.list",
      status = "olo.agent.status",
      read = "olo.agent.read",
      tail = "olo.agent.read",
      watch = "olo.agent.watch",
      wait = "olo.agent.watch",
      send = "olo.agent.send",
      input = "olo.agent.send",
      approve = "olo.agent.approve",
      stop = "olo.agent.stop",
      close = "olo.agent.stop",
      kill = "olo.agent.stop",
      prune = "olo.agent.prune",
      focus = "olo.agent.focus",
    }
    local act = map[sub]
    if not act then
      fail("usage: olo agent <start|list|status|read|watch|send|approve|stop|prune|focus> [ARGS…]", 2)
    end
    return act, { args = opt_args(rest), cwd = os.getenv("PWD") or "" }
  end,
})[cmd]
if not asked then
  fail([[usage: olo agent <start|list|status|read|watch|send|approve|stop|prune|focus> [ARGS…]
       olo agent targets [--json]
       olo agent tell REFERENCE (TEXT… | --file PATH) [--wait SECS] [--json]
       olo vault list [--json]
       olo vault read ID | PROGRAM
       olo open URL | PATH
       olo get rex://local/PATH [DEST] | olo ls rex://local/PATH
       olo op ARGS… | olo screen ARGS… | olo forward ARGS…
       olo send PATH… | olo sync ARGS… | olo run [--cwd DIR] -- COMMAND…
       olo notify TITLE [BODY] | olo clipboard TEXT | olo paste
       olo ui <open|update|next|close> …]], 2)
end
local action, a = asked()

local function base64_of(path, remove)
  local ok, b = pcall(rex.exec, { "sh", "-c", 'base64 < "$1"', "sh", here_path(path) })
  if remove then os.remove(path) end
  if not (ok and b and b.ok) then fail("couldn't read " .. path .. " to send it to the Olo desktop", 1) end
  return (b.stdout or ""):gsub("[\r\n]", "")
end
-- op parses octal after stripping any 0o prefixes. Give chmod the
-- digits alone so a leading plus never means "add these permissions".
local function file_mode(value)
  if not value then return nil end
  local i = 1
  while value:sub(i, i + 1) == "0o" do i = i + 2 end
  return value:sub(i):match("^%+?0*([0-7]?[0-7]?[0-7])$")
end
local force, mode = false, "600"
local option_error
-- op's standard input (kept by `olo`) and the files its flags read are
-- this host's: sent with it, as the desktop takes nothing of its own
-- for a host (`bridge::OpCarry`).
if cmd == "op" then
  -- Match op's Args::parse. A value can look like a switch, and the
  -- last spelling of --force decides whether to replace a host file.
  local switches = { f = "force", h = "help", n = "no-newline", v = "version" }
  local names = "reveal otp force no-newline no-masking raw help version debug no-color iso-timestamps cache include-archive all favorite long dry-run archive no-warning strict"
  for name in names:gmatch("%S+") do switches[name] = name end
  local values = {}
  local flags = "account format vault current-vault destination-vault categories category fields tags template title url env-file file-mode in-file i out-file o"
  for name in flags:gmatch("%S+") do values[name] = true end
  local reads = { i = true, ["in-file"] = true, template = true, ["env-file"] = true }
  local inputs, last, words, i = {}, {}, {}, 1
  local help, strict = false, false
  while i <= #args and args[i] ~= "--" do
    local flag = args[i]:match("^%-%-?(.+)$")
    if flag then
      local name, value = flag:match("^([^=]*)=(.*)$")
      name = name or flag
      local switch = switches[name]
      if switch then
        local setting = (value or "true"):lower()
        local archive = switch == "include-archive" and (setting == "0" or setting == "1" or setting == "yes" or setting == "no")
        if setting ~= "true" and setting ~= "false" and not archive then
          option_error = "--" .. switch .. " needs true or false"
          break
        end
        if switch == "force" then force = setting == "true" end
        if switch == "help" then help = setting == "true" end
        if switch == "strict" then strict = setting == "true" end
      elseif values[name] then
        local first, attached = i, value ~= nil
        if not value then
          i = i + 1
          value = args[i]
        end
        if reads[name] then
          local kind = name == "i" and "in-file" or name
          inputs[#inputs + 1] = { name = kind, path = value, first = first, last = i }
          last[kind] = first
        end
        if name == "format" then
          local format = (value or ""):lower()
          if format ~= "human" and format ~= "json" then
            option_error = "--format needs human or json"
            break
          end
        elseif name == "file-mode" then
          mode = file_mode(value)
          -- Even an older desktop must be able to read its copy.
          -- Leave malformed values for op to check when it uses the mode.
          if mode then args[i] = attached and "--file-mode=0600" or "0600" end
        end
      elseif name == "config" or name == "encoding" or name == "session" then
        option_error = "Olo's op does not support --" .. name .. "."
        break
      elseif name ~= "generate-password" and name ~= "ssh-generate-key" then
        option_error = "unknown option " .. args[i]:match("^[^=]*")
        break
      end
    else
      words[#words + 1] = args[i]
    end
    i = i + 1
  end
  help = help or #words == 0 or (#words == 1 and words[1] == "help")
  -- The desktop checks whether the host may ask before op reports
  -- unsupported strict mode. A refusal still goes to the host's op.
  local skip_input = help or (strict and #words == 1 and words[1] == "inject")
  -- A skipped input may be a pipe. Omit the flag too so an older
  -- desktop will never ask for a file we deliberately left out.
  local paths, skip = {}, {}
  for _, file in ipairs(inputs) do
    if skip_input or (file.name ~= "env-file" and last[file.name] ~= file.first) then
      skip[file.first], skip[file.last] = true, true
    elseif not file.path or file.path == "" then
      option_error = option_error or "--" .. file.name .. " needs a file name"
    else
      paths[#paths + 1] = file.path
    end
  end
  if next(skip) then
    local keep = {}
    for at, arg in ipairs(args) do
      if not skip[at] then keep[#keep + 1] = arg end
    end
    a.args = opt_args(keep)
  end
  -- Older copies of olo leave a named input file for Lua to remove,
  -- even when a bad option means we won't read it.
  local stdin = os.getenv("OLO_BRIDGE_STDIN")
  if stdin and stdin ~= "" then
    local remove = os.getenv("OLO_BRIDGE_STDIN_KEPT") ~= "1"
    if not option_error and not skip_input then a.stdin = base64_of(stdin, remove)
    elseif remove then os.remove(stdin) end
  end
  if not option_error and #paths > 0 then
    a.files = {}
    for _, path in ipairs(paths) do a.files[path] = base64_of(path) end
  end
elseif cmd == "screen" or cmd == "get" or cmd == "fetch" or cmd == "agent" then
  force, mode = true, "644"
end

local list, err = rex.call("client.list", {})
-- (69: the desktop couldn't be asked, here or for this. The desktop
-- commands beside this go on to the host's own then.)
if not list then fail("the Rex server here didn't answer: " .. fmt_err(err), 69) end
local apps = attached(list)
if #apps == 0 then
  if wanted then fail("the selected Olo desktop isn't attached here. Check REX_CLIENT.", 69) end
  fail("no Olo desktop is attached here. Open this Rex session in Olo.", 69)
end
-- This is a process of its own, which doesn't know which client took the
-- run. Tell each. The run's ID means nothing to the others.
if cmd == "run_cancel" then
  for _, id in ipairs(apps) do pcall(perform, id, action, a, 2000) end
  os.exit(0)
end
local app = choose(apps)
if not app then fail("more than one Olo desktop is connected. Set REX_CLIENT to the client ID from rex client ls --json.", 69) end

-- With no desktop, the host's op gets the original pipe. Otherwise
-- reject bad options here. The shell left stdin alone, and an older
-- desktop could accept the option and overwrite a file with empty input.
if option_error then fail(option_error) end

-- (69 says the desktop wasn't asked, and the caller may do it here
-- instead. Once the desktop has answered at all it has the request: an
-- answer lost after that says nothing of whether it was done, and a
-- caller that went on to do it here could do it twice (a vault item
-- made on the desktop and again by the host's own `op`). 75 then: not
-- known, try again.)
-- (`op` is 75 from its first asking: it may change a vault, and an
-- error from the asking itself doesn't say whether the desktop got it.
-- The other commands' first asking stays 69: a link opened twice is
-- better than one not opened.)
local asked_once = false
local function ask(name, with, on_loss)
  local r, why = perform(app, name, with)
  if not r then
    if on_loss then on_loss() end
    if asked_once or cmd == "op" then fail("the Olo desktop was asked and its answer was lost (" .. fmt_err(why) .. "): whether it was done isn't known; nothing more was done here", 75) end
    fail(fmt_err(why), 69)
  end
  if cmd == "op" and (type(r.result) ~= "table" or
      (type(r.result.ok) ~= "boolean" and not named(r.result.pending))) then
    if on_loss then on_loss() end
    fail("the Olo desktop didn't confirm the result. Check before asking again.", 75)
  end
  asked_once = true
  return r.result or {}
end

local r = ask(action, a)
if cmd == "run" then
  local function flush_chunk(chunk)
    if chunk.stdout and chunk.stdout ~= "" then
      io.write(chunk.stdout)
      io.stdout:flush()
    end
    if chunk.stderr and chunk.stderr ~= "" then
      io.stderr:write(chunk.stderr)
      io.stderr:flush()
    end
  end
  flush_chunk(r)
  while not r.done and r.id and r.id ~= "" do
    r = ask("olo.run.poll", { id = r.id })
    flush_chunk(r)
  end
  local code = type(r.data) == "table" and tonumber(r.data.code) or nil
  os.exit(r.ok and 0 or ((code and code ~= 0) and code or 1))
end
while r.pending do r = ask("olo.wait", { id = r.pending }) end

-- Ask for one piece at a time. Decoding a 600 kB piece byte by byte
-- exhausted the stack in Rex's Lua.
local function transfer(f, part, draft, discard)
  local offset = 0
  repeat
    local piece = ask("olo.file", { id = f.id, offset = offset }, discard)
    if not piece.ok or type(piece.base64) ~= "string" or type(piece.done) ~= "boolean" or type(piece.count) ~= "number"
        or piece.count < 0 or (piece.count == 0 and not piece.done) then
      return nil, "the desktop didn't send the whole file"
    end
    local b64, err = io.open(part, "wb")
    if not b64 then return nil, err end
    local wrote, why = b64:write(piece.base64)
    local closed, close_err = b64:close()
    if not wrote or not closed then return nil, why or close_err end
    local decoded = rex.exec({ "sh", "-c", 'umask 077 && base64 -d < "$1" >> "$2"', "sh", part, draft })
    if not (decoded and decoded.ok) then return nil, "base64 couldn't decode the file" end
    offset = offset + piece.count
  until piece.done
  local file, err = io.open(draft, "rb")
  if not file then return nil, err end
  local size = file:seek("end")
  file:close()
  if size ~= offset or (f.size and size ~= f.size) then return nil, "the file arrived incomplete" end
  return true
end

-- Even with --force, don't open a pipe or replace a device with a file.
-- Replacing an ordinary link leaves its target alone.
local function destination(path)
  local check = rex.exec({ "sh", "-c", [[
    if [ -L "$1" ]; then
      if [ ! -e "$1" ] || [ -f "$1" ] || [ -d "$1" ]; then echo link; fi
    elif [ ! -e "$1" ]; then echo new
    elif [ -f "$1" ]; then
      if [ -s "$1" ]; then echo file; else echo empty; fi
    fi]], "sh", path })
  if check and check.ok then return (check.stdout or ""):match("^%w+") end
end

-- Several saves can see the same empty file. Lock its directory from
-- the final check through any rollback. The shell closes the descriptor
-- on exit, so the lock needs no file of its own.
local function replace_empty(draft, here)
  local swap = rex.exec({ "sh", "-c", [[
    empty_file() {
      # stat without -L reports the link itself. A regular file's mode starts with hex 8.
      meta=$(stat -c '%f:%s' "$1") || return 1
      case "$meta" in 8???:0) return 0 ;; *) return 1 ;; esac
    }
    identity() { stat -c '%d:%i:%f:%s:%y' "$1"; }
    unchanged() {
      [ -n "$digest" ] && [ "$(identity "$1")" = "$ours" ] &&
        current=$(sha256sum < "$1") && [ "$current" = "$digest" ]
    }
    exchange() { mv --exchange --no-copy -T "$1" "$2"; }
    ours=$(identity "$1") || { echo failed; exit; }
    # A write-only draft can still be published. Keep it if rollback can't verify its bytes.
    digest=$(sha256sum < "$1") || digest=
    {
      flock -w 5 9 || { echo failed; exit; }
      empty_file "$2" || { echo refused; exit; }
      if exchange "$1" "$2"; then
        # A writer outside the bridge can change the file despite the lock.
        if empty_file "$1"; then echo saved; exit; fi
      elif unchanged "$1"; then
        echo failed
        exit
      elif [ "$(identity "$2")" != "$ours" ]; then
        exit 1
      fi
      # mv can be interrupted after the swap. Check what came back even on error.
      exchange "$1" "$2"
      if unchanged "$1"; then echo refused; fi
    } 9<"${2%/*}/" || echo failed]], "sh", draft, here })
  local result = swap and swap.ok and (swap.stdout or ""):match("^%w+")
  if result == "saved" then return true end
  if result == "failed" then return nil, "couldn't create the file without replacing another one" end
  local why = "the file changed during the transfer"
  if result == "refused" then return nil, why end
  -- A failed rollback can leave someone else's bytes at the draft path.
  return nil, why .. " (" .. draft .. ")", true
end

local function publish(f, draft, here, target)
  if f.to then
    local changed = rex.exec({ "chmod", mode, draft })
    if not (changed and changed.ok) then return nil, "couldn't set the file mode" end
    -- Claim a free name in one step.
    if target == "new" then
      local linked = rex.exec({ "link", draft, here })
      if linked and linked.ok then return true end
      return nil, "couldn't create the file without replacing another one"
    elseif target == "empty" then
      return replace_empty(draft, here)
    elseif cmd == "op" and not destination(here) then
      return nil, "the file changed during the transfer"
    end
  end
  local ok, err = os.rename(draft, here)
  return ok, err
end

local function save(f, here)
  -- Keep both the encoded piece and the draft private. A draft beside
  -- its destination can be renamed even if the bridge runs on tmpfs.
  local parent = here:match("^(.*/)[^/]+$")
  if not parent then return nil, "missing file name" end
  local target
  if f.to then
    if not mode then return nil, "invalid file mode" end
    if not force or cmd == "op" then
      target = destination(here)
      if not target then return nil, "write failed" end
      if force then target = "force"
      elseif target ~= "new" and target ~= "empty" then return nil, "file exists, use --force to replace it" end
    end
  end
  local made = rex.exec({ "sh", "-c", 'umask 077 && mkdir -p "$1" && mktemp -d "$1.olo-XXXXXXXX"', "sh", parent })
  if not (made and made.ok and made.stdout and made.stdout ~= "") then return nil, "couldn't create a temporary folder" end
  local folder = made.stdout:gsub("\n$", "")
  local part, draft = folder .. "/piece", folder .. "/file"
  local keep
  local function discard()
    os.remove(part)
    if not keep then os.remove(draft) end
    os.remove(folder)
  end
  local ok, err = transfer(f, part, draft, discard)
  if ok then ok, err, keep = publish(f, draft, here, target) end
  discard()
  return ok, err
end

local out = r.stdout or ""
local dir = os.getenv("OLO_BRIDGE_DIR") or "/var/tmp/olo-rex-bridge"
local failed = false
local function report(path, why)
  failed = true
  io.stderr:write("olo: couldn't write " .. path .. " (" .. (why or "write failed") .. ")\n")
end
-- Print binary output after the text, once the paths in it are local.
local printed = {}
for _, f in ipairs(r.files or {}) do
  local name = (f.path:match("([^/]+)$") or "picture.png"):gsub("[^%w%._-]", "_")
  local here = f.to and here_path(f.to) or dir .. "/" .. name
  if f.to and (cmd == "get" or cmd == "fetch") then
    local is_dir = rex.exec({ "sh", "-c", '[ -d "$1" ]', "sh", here })
    if is_dir and is_dir.ok then
      here = here:gsub("/+$", "") .. "/" .. name
    end
  end
  if f.stdout then here = dir .. "/stdout." .. f.id end
  local ok, err = save(f, here)
  -- Older desktops printed the private draft's path instead of the host name.
  if cmd == "op" and f.to and (out == f.path .. "\n" or out:match("^/[^\n]*/olo%-rex%-op%-%x+/out%-%d+\n$")) then
    out = ok and here .. "\n" or ""
  end
  if not ok then
    report(f.to or here, err)
  elseif f.stdout then
    printed[#printed + 1] = here
  elseif cmd ~= "op" and not (cmd == "agent" and (f.path == here or out:sub(1, 1) == "{")) then
    -- The hub already resolved the paths in an agent's JSON answer.
    local at, to = out:find(f.path, 1, true)
    while at do
      out = out:sub(1, at - 1) .. here .. out:sub(to + 1)
      at, to = out:find(f.path, at + #here, true)
    end
  end
end
if not io.write(out) then report("standard output") end
for _, p in ipairs(printed) do
  local file, err = io.open(p, "rb")
  if file then
    local bytes, why = file:read("*a")
    file:close()
    if not bytes or not io.write(bytes) then report("standard output", why) end
  else
    report("standard output", err)
  end
  os.remove(p)
end
if not io.stdout:flush() then report("standard output") end
if r.stderr and r.stderr ~= "" then
  if not io.stderr:write(r.stderr) or not io.stderr:flush() then failed = true end
end
local code = type(r.data) == "table" and tonumber(r.data.code) or nil
if not r.ok then os.exit((code and code ~= 0) and code or 1) end
os.exit(failed and 1 or 0)
