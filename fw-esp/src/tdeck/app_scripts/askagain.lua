-- Asks again after every answer, and all the time after a refusal: "wait", then "off" after three.
local count = {}
local ch = channels.list()[1]
local function ask()
  local ok, why = send.ask{chat = ch.chat, text = "Test again", done = function(how) print("answer", how) ask() end}
  why = ok and "asked" or why
  count[why] = (count[why] or 0) + 1
  if count[why] == 1 or count[why] % 50 == 0 then print(why, count[why]) end
end
if ch then timer.every(200, ask) else print("no channel") end
