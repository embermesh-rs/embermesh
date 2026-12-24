-- Asks over its own picture, with a click or a key, and goes on drawing in the same function.
local n = 0
local function draw() n = n + 1 gfx.clear((n * 2113) % 65536) return gfx.present() end
input.on(function(kind)
  if kind ~= "click" and kind ~= "key" then return end
  local ch = channels.list()[1]
  if not ch then print("no channel") return end
  print("asked", send.ask{chat = ch.chat, text = "Test over a picture", done = function(how)
    print("answer", how, "pixels", draw())
  end})
  for _ = 1, 3 do print("pixels while asked", draw()) end
end)
draw()
