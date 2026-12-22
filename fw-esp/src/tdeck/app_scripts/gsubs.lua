-- The same through nested gsub callbacks, sort and metamethods, which use more C stack per level.
local most = 0
local function f(n)
  most = math.max(most, n)
  pcall(string.gsub, "x", "x", function() f(n + 1) end)
  pcall(table.sort, {2, 1}, function() f(n + 1) return false end)
  pcall(string.format, "%.99f %5.99s", 1e300, ("y"):rep(99))
  pcall(gfx.text, 0, 0, "Tiefe " .. n, 0xFFFF)
end
local ok = pcall(function()
  local function g(n) most = math.max(most, n)
    pcall(string.gsub, "x", "x", function() g(n + 1) end)
    pcall(string.format, "%.99f", 1e300)
    pcall(gfx.text, 0, 0, "depth", 0xFFFF)
  end
  g(1)
end)
log("depth " .. most)
timer.after(1000, function() log("done") end)
f(1)
