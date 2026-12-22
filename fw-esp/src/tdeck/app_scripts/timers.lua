-- Timers that are due at once, for ever: every handler is short, so nothing but the user ends it.
gfx.clear(0xF81F) gfx.present()
local n = 0
local function again() n = n + 1 timer.after(0, again) if n % 5000 == 0 then log(n) end end
for _ = 1, 8 do again() end
