local t = setmetatable({}, {__mode = "k"})
local k = {} root = k
for i = 1, 600 do local n = {} t[k] = {n} k = n end
while true do collectgarbage() end
