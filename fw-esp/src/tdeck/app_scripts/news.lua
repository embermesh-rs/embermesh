-- Shows nothing and waits for messages. Bksp or the hold closes it. Prints numbers only.
local at = select(2, messages.since())
print("contacts", #contacts.list(), "channels", #channels.list())
messages.on(function()
  local list, next, lost = messages.since(at)
  while #list > 0 do
    print("new", #list, "lost", lost)
    at = next
    list, next, lost = messages.since(at)
  end
end)
