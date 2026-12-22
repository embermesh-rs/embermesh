local t = {5, 2, 8, 1, 9, 3, x = 1, [2.5] = 2, [true] = 3}
table.sort(t) table.sort(t, function(a, b) return a > b end)
table.insert(t, 7) table.insert(t, 1, 0) table.remove(t, 2) table.remove(t)
print(table.concat(t, ",", 1, #t), #t, select("#", table.unpack(t)), select(-1, 1, 2, 3))
table.move(t, 1, 3, 2) table.move(t, 2, 4, 1, {})
for i = 1, 100 do t[i * 1024] = i t[tostring(i)] = i end
for k, v in pairs(t) do if type(k) == "string" then t[k] = nil end end
local n = 0 for k, v in next, t do n = n + 1 end print(n, rawlen(t), rawequal(t, t), next({}))
local m = {__index = function(_, k) return k end, __newindex = function(t, k, v) rawset(t, k, v) end,
  __len = function() return 4 end, __call = function(_, ...) return ... end, __eq = function() return true end,
  __lt = function() return true end, __le = function() return false end, __concat = function() return "c" end,
  __unm = function() return 1 end, __add = function(a, b) return 2 end, __name = "M",
  __tostring = function() return "m" end, __pairs = function(t) return next, {1}, nil end, __metatable = "no"}
local a, b = setmetatable({}, m), setmetatable({}, m)
print(a.k, #a, a(1, 2), a == b, a < b, a <= b, a .. b, -a, a + 1, tostring(a), getmetatable(a))
a.z = 1 for k in pairs(a) do print(k) end print(table.concat(a, " "), table.unpack(a))
print(pcall(setmetatable, a, {}), pcall(rawset, t, nil, 1), pcall(next, {}, "x"))
local w = setmetatable({}, {__mode = "k"}) for i = 1, 50 do w[{}] = {i} end
collectgarbage() print(next(w), collectgarbage("count") > 0) collectgarbage("generational")
for i = 1, 500 do t[i % 50 + 1] = {i, {i}} end collectgarbage("step") collectgarbage("incremental", 100, 200, 5)
for i = 1, 500 do t[i % 50 + 1] = {i, {i}} end collectgarbage("stop") collectgarbage("restart")
