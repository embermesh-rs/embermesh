local keep = {}
local function fill(size) while true do keep[#keep + 1] = ("x"):rep(size) .. #keep end end
for _, size in ipairs{50000, 5000, 500, 50, 0} do pcall(fill, size) end
error(123)
