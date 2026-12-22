-- Error handlers that fail or never end.
xpcall(error, function() error("again") end)
local function h(m) return xpcall(error, h, m) end h()
xpcall(function() while true do end end, function() while true do end end)
