-- Formats the longest number at every depth it can reach.
local deepest = 0
local function down(n)
  deepest = math.max(deepest, n)
  pcall(down, n + 1)
  pcall(string.format, "%.99f", 1e300)
  pcall(string.gsub, "a", "a", function() string.format("%.99f", 1e300) end)
  pcall(string.format, "%s", setmetatable({}, {__tostring = function() return string.format("%.99f", 1e300) end}))
end
down(1)
log("depth " .. deepest .. ", length " .. #string.format("%.99f", 1e300))
