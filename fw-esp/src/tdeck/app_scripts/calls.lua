-- Every call that is answered without a card, over and over, as fast as it goes.
local rounds, big = 0, string.rep("x", 4000)
local function word(...) local _, w = ... return tostring(w) end
print(API, node.info().uptime, word(store.set("k", big)), word(store.get("k")), word(store.keys()),
  word(assets.read("NONE.TXT")), word(ui.value("none")))
print("bad", pcall(store.get, 5), pcall(assets.read, "../x"), pcall(contacts.list))
timer.every(1, function()
  for _ = 1, 20 do node.info() store.set("k", big) end
  rounds = rounds + 1
  if rounds % 100 == 0 then print("rounds", rounds) end
end)
