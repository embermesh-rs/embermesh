-- Large arrays, with and without a comparison of its own.
local function fill(n) local t = {} for i = 1, n do t[i] = math.random(1000000) end return t end
local t = fill(8000) table.sort(t)
for i = 2, #t do assert(t[i - 1] <= t[i]) end
t = fill(4000) table.sort(t, function(a, b) return a > b end)
for i = 1, 200 do t[i] = tostring(i) end for i = 201, #t do t[i] = nil end table.sort(t)
log("sorted")
