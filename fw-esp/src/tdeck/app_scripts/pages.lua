-- A page with every kind of item, dialogs over it, and a second page. The timer changes a label.
local n = 0
local function first()
  ui.page{items = {
    ui.label{text = "Clicks: " .. n, style = "bold"},
    ui.field{id = "name", text = "abc", max = 20, on_enter = function() print("field", #ui.value("name")) end},
    ui.button{text = "Add one", on_click = function() n = n + 1 first() end},
    ui.button{text = "Ask", on_click = function()
      ui.dialog{text = "Which one?", buttons = {"One", "Two"}, on_pick = function(i) print("picked", i) end}
    end},
    ui.list{items = {"a", "b", "c", "d", "e", "f"}, on_pick = function(i)
      ui.page{items = {ui.label{text = "Row " .. i}}, back = first}
    end},
  }, back = ui.close}
end
first()
timer.every(5000, function() print("alive") end)
