-- Calls the functions that need the most C stack right above the limit, from every depth there is.
-- One combination per timer, over and over, so that interrupts of every kind come upon them.
local t = {} for i = 1, 100 do t[i] = (i * 7919) % 101 end
local mt = setmetatable({}, {__tostring = function() return "x" end})
local calls = {
  function() return string.format("%.99f", 1e300) end,
  function() return string.format("%99.99f", -1e-300) end,
  function() return string.format("%a", 0.1) end,
  function() return string.format("%q", 0.1) end,
  function() return tostring(0.1) .. tostring(mt) end,
  function() return tonumber("123.456e-300") end,
  function() table.sort(t, function(a, b) return a > b end) table.sort(t) end,
  function() return table.concat(t, ",") end,
  function() return ("a"):rep(40):find("a-a-b") end,
  function() return string.pack("i4zs2", 1, "a", "b") end,
  function() return string.rep("x", -1, 5, {}) end,
  function() return print(1, 2) end,
  function() return error({}) end,
  function() return collectgarbage() end,
  function() return timer.after(-1, 2) end,
  function() return coroutine.wrap(tostring)() end,
  function() return require("none") end,
  function() return gfx.text(1 << 40, 5, "depth", 0xFFFF) end,
  function() return gfx.text(5, 5, "depth 1234567890 WAVES", 0xFFFF) end,
  function() return gfx.present() end,
}
local call, pad, rounds = 1, 0, 0
local function step()
  local leaf = calls[call]
  local function down() pcall(leaf) pcall(string.gsub, "x", "x", down) end
  local start = down
  for _ = 1, pad do
    local f = start
    -- `sort` compares more than once.
    local ran = false
    start = function()
      table.sort({1, 2}, function() if not ran then ran = true f() end return false end)
    end
  end
  pcall(start)
  pad = pad + 1
  if pad == 12 then pad = 0 call = call + 1 end
  if call > #calls then call = 1 rounds = rounds + 1 log("round " .. rounds) end
  timer.after(1, step)
end
timer.after(1, step)
