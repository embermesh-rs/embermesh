-- Draws, counts its events and seconds, and ends on "q".
local events, seconds, x, y, last = 0, 0, 150, 110, "none"
local function draw()
  gfx.clear(0x0841)
  gfx.rect(0, 0, 320, 24, 0x1926)
  gfx.text(8, 4, "Hello", 0xFFFF)
  gfx.text(8, 40, "seconds " .. seconds .. "   events " .. events, 0xFFFF)
  gfx.text(8, 60, "last: " .. last, 0xFE08)
  gfx.rect(x, y, 20, 20, 0xF800)
  gfx.present()
end
input.on(function(kind, a, b, phase)
  events = events + 1
  last = kind .. " " .. tostring(a) .. " " .. tostring(b) .. " " .. tostring(phase)
  log("event " .. last)
  if kind == "key" and a == "q" then return input.on(nil), timer.cancel(tick) end
  if kind == "ball" then x, y = x + a * 8, y + b * 8 end
  if kind == "touch" then x, y = a - 10, b - 10 end
  draw()
end)
tick = timer.every(1000, function() seconds = seconds + 1 draw() end)
draw()
log("hello is up")
