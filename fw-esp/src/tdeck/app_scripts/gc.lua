log(select(2, pcall(setmetatable, {}, {__gc = function() end})))
local m = {} local t = setmetatable({}, m) m.__gc = function() log("finalizer ran") end
t = nil collectgarbage() collectgarbage()
log("done")
