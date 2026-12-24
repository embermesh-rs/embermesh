-- Asks and never comes back: the time limit closes it, and the question goes with it.
local ch = channels.list()[1]
print("asked", ch and send.ask{chat = ch.chat, text = "Must not be sent", done = print})
while true do end
