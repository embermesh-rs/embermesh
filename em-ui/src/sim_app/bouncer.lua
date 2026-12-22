-- The simulator's sample app: a ball that follows the trackball, and a score.
local x, y, score = 60, 60, 0
local ball = ("\248\0"):rep(16 * 16)

local function draw()
  gfx.clear(0x0841)
  gfx.rect(0, 0, 320, 24, 0x1926)
  gfx.text(8, 4, "Bouncer", 0xFFFF)
  gfx.text(230, 4, "Score " .. score, 0xFE08)
  for i = 0, 7 do gfx.rect(20 + i * 36, 40, 32, 10, 0x07E0 >> i) end
  gfx.blit(x, y, 16, 16, ball)
  gfx.text(8, 218, "Grüße! Roll the ball, press Q to leave.", 0xA514)
  gfx.present()
end

input.on(function(kind, a, b)
  if kind == "ball" then
    x, y, score = x + a * 8, y + b * 8, score + 1
  elseif kind == "key" and a == "q" then
    input.on(nil)
  elseif kind == "click" then
    -- The mistake the error page shows.
    score = score + bonus
  end
  draw()
end)
draw()
