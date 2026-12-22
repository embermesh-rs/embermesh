local util = require("util") local x, y, left = 10, 20, 5
local sprite = ("\248\0"):rep(16 * 16)
local function draw() gfx.clear(0) gfx.blit(x, y, 16, 16, sprite, 0xF800) gfx.rect(x - 3, y, 5, 300, 0x07E0)
  gfx.text(4, 4, "score " .. left, 0xFFFF) return pcall(gfx.present, left % 2 == 0) end
input.on(function(kind, a, b, phase)
  if kind == "key" and a == "q" then input.on(nil) elseif kind == "ball" then x, y = x + a, y + b
  elseif kind == "touch" and phase ~= "up" then x, y = a, b end
  draw()
end)
local id id = timer.every(33, function() left = left - 1 x = util.clamp(x + 7, 0, 300) draw()
  if left == 0 then timer.cancel(id) timer.after(5, function() log(timer.now()) input.on(nil) end) end end)
draw() log(util.name, select(2, pcall(require, "util.none")))
