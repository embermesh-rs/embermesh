local function fib(n) if n < 2 then return n end return fib(n - 1) + fib(n - 2) end
print(fib(12), select(2, pcall(error, {code = 1})).code)
local co = coroutine.create(function(a, b)
  local c = coroutine.yield(a + b) local d, e = coroutine.yield(c * 2) error("end " .. d .. e)
end)
print(coroutine.resume(co, 1, 2)) print(coroutine.resume(co, 5)) print(coroutine.resume(co, "x", "y"))
print(coroutine.status(co), coroutine.resume(co), coroutine.isyieldable(), coroutine.close(co))
local gen = coroutine.wrap(function() for i = 1, 3 do pcall(function() coroutine.yield(i) end) end end)
print(gen(), gen(), gen()) print(pcall(coroutine.wrap(function() error("in wrap") end)))
print(xpcall(function() local x = nil; return x.y end, function(m) return "handled " .. m end))
print(pcall(function() local x <const>, y <close> = 1, nil goto done do return x end ::done:: end))
for i = 10, 1, -3 do if i == 4 then goto continue end log(i) ::continue:: end
for i = 1.0, 2.0, 0.25 do local f = function() i = i + 1 return i end f() end
local i = 0 repeat local j = i i = i + 1 until j > 5 while true do i = i - 1 if i < 0 then break end end
local function va(...) local a, b = ... local t = {...} return #t, ..., (...) end print(va(1, 2, 3), (va()))
local up = {} for k = 1, 3 do up[k] = function() k = k + 1 return k end end print(up[1](), up[1](), up[2]())
print(1 << 63, 1 << 64, -1 >> 1, ~0, 3 ~ 5, 7 // 2, 7.5 // 2, 2 ^ 0.5, 1 == 1.0, math.type(1), not nil and 1 or 2)
print(pcall(function() return 1 // 0 end), pcall(function() return {} .. "x" end), pcall(function() return #5 end))
print(math.floor(-3.5), math.ceil(3.2), math.max(1, 2.5), math.fmod(-7, 3), math.tointeger(3.0), math.ult(1, -1),
  math.abs(math.mininteger), math.sqrt(2), math.random(3) <= 3, pcall(math.random, 2, 1), math.huge // 1)
