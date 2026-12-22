-- Takes the screen, waits.
gfx.clear(0x8410) gfx.text(90, 110, "Waiting for input", 0xFFFF) gfx.present()
input.on(function(...) log("got", ...) print(...) gfx.rect(10, 200, 300, 20, math.random(65535)) gfx.present() end)
