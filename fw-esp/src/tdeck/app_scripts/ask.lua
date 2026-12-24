-- A page that asks to send to the first channel. A timer shows that the app stands still meanwhile.
local ticks, said = 0, "nothing yet"
local show
local function ask()
  local ch = channels.list()[1]
  if not ch then print("no channel") return end
  local before = ticks
  print("asked", send.ask{chat = ch.chat, text = "Test of an app", done = function(how)
    said = how
    print("answer", how, "ticks meanwhile", ticks - before)
    show()
  end})
end
show = function()
  ui.page{items = {
    ui.label{text = "Last answer: " .. said},
    ui.button{text = "Ask to send", on_click = ask},
    ui.field{id = "f", text = "", max = 20},
  }, back = ui.close}
end
show()
timer.every(100, function() ticks = ticks + 1 end)
messages.on(function() print("news") end)
