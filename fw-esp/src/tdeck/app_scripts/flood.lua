-- Shows pages without end: each waits for its turn, which counts as the app's own time.
local n = 0
while true do n = n + 1 ui.page{items = {ui.label{text = "Page " .. n}}} end
