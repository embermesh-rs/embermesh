local function show(v, n)
  if type(v) ~= "table" or n > 4 then return tostring(v) end
  local parts = {}
  for k, x in pairs(v) do parts[#parts + 1] = tostring(k) .. "=" .. show(x, n + 1) end
  table.sort(parts)
  return "{" .. table.concat(parts, " ") .. "}"
end
local function try(f, ...)
  local r = table.pack(pcall(f, ...))
  for i = 1, r.n do r[i] = show(r[i], 0) end
  log(table.concat(r, " "))
end
local deep = {{{{{1}}}}}
local me = {} me.me = me
local odd = setmetatable({1, 2, x = 3}, {__index = print, __len = function() return 9 end})
for _, v in ipairs{1, 2.0, 2.5, "text", {1, 2, 3}, {a = 1, b = {true}}, deep, me, odd, print, ("x"):rep(9000)} do
  try(store.set, "key", v)
end
try(store.get, "key") try(store.keys) try(store.saved)
try(assets.read, "a.dat", 0, 100)
try(node.info) try(contacts.list) try(contacts.list, 32) try(channels.list)
try(messages.list, "#0", 1 << 40) try(messages.since) try(messages.since, 7)
local n = 0
local function page()
  n = n + 1
  local rows = {}
  for i = 1, n * 3 do rows[i] = "row " .. i end
  try(ui.page, {
    items = {
      ui.label{text = "Hello", style = "bold"},
      ui.field{id = "name", text = "x", max = 20, on_enter = function() try(ui.value, "name") end},
      ui.button{text = "Ask", on_click = function()
        try(ui.dialog, {text = "Sure?", buttons = {"Yes", "No"}, on_pick = function(i) log(i) page() end})
      end},
      ui.list{items = rows, on_pick = log},
    },
    back = function() if n > 3 then ui.close() else page() end end,
  })
end
page()
try(location.get)
try(sound.play, {{440, 200}, {0, 50}, {880, 200}})
try(sound.play, {{1, 2}, 3, {}})
try(sound.stop)
try(messages.on, function() try(messages.since, n) end)
try(send.ask, {chat = "@a1b2c3d4e5f6", text = "hi", done = function(how) log(how) page() end})
timer.after(50, function() gfx.clear(0) try(gfx.present) page() end)
