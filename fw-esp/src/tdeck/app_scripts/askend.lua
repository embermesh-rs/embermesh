-- Asks and fails at once: the question goes before anybody can answer it.
local ch = channels.list()[1]
print("asked", ch and send.ask{chat = ch.chat, text = "Must not be sent", done = print})
error("on purpose")
