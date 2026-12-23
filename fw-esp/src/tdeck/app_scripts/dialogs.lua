-- Dialogs over a picture: a click opens a large one, whose first button opens a smaller one.
local function draw(c) gfx.clear(c) gfx.text(8, 8, "Click for a dialog", 0xFFFF) gfx.present() end
input.on(function(kind)
  if kind ~= "click" then return end
  ui.dialog{
    text = "A long text that takes several lines, so that the panel of this dialog is much larger than that of the next one.",
    buttons = {"Smaller", "End", "Picture"},
    on_pick = function(i)
      if i == 1 then ui.dialog{text = "Small", buttons = {"OK"}}
      elseif i == 2 then ui.close()
      else draw(0x07E0) end
    end,
  }
end)
draw(0x001F)
