for i = 1, 200 do
  local t = {} for j = 1, i do t[j] = math.random(100) end
  pcall(table.sort, t, function() return math.random(2) == 1 end)
end
log("still here")
table.sort(setmetatable({}, {__len = function() return (1 << 31) - 2 end,
  __index = function() return 1 end, __newindex = function() end}))
