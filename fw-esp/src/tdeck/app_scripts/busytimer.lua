-- main.lua and a first handler are fine; the second handler hangs.
gfx.clear(0x7BEF) gfx.present()
timer.after(300, function() log("fine") end)
timer.after(600, function() log("hangs") while true do end end)
