-- Thousands of long strings compared in one call.
local s = ("x"):rep(60000)
math.max(table.unpack(setmetatable({}, {__index = function() return s end}), 1, 4000))
