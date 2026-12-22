-- An error handler that prints for ever, after a picture.
gfx.clear(0xFD20) gfx.present()
xpcall(function() error("x") end, function() while true do print("from the handler") end end)
