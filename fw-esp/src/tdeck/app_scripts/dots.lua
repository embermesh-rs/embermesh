-- The smallest picture, as fast as it goes.
gfx.present(true)
while true do gfx.rect(math.random(320) - 1, math.random(240) - 1, 1, 1, 0xFFFF) gfx.present() end
