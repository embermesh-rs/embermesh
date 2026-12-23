-- Notes: a list of short texts. An example of an app made of ready-made pages, without any drawing.
-- Each note is one entry of `store`; its key is a number that grows, so the newest is the last.
-- `store` is in the memory of the device, which writes it to the card a few seconds after a change.

local MAX_NOTES = 100  -- as many rows as a list can have
local MAX_TEXT = 64    -- as much as a field can hold
local ROW = 40         -- as much as a row can show

local show_list  -- the functions below call each other
local waiting    -- the timer that runs while the list says "Not on the card yet"

-- The keys in the order the notes were made; nil and a word when there is no way to read them.
local function sorted_keys()
  local keys, why = store.keys()
  if not keys then return nil, why end
  table.sort(keys, function(a, b) return tonumber(a) < tonumber(b) end)
  return keys
end

-- Changes one note (nil removes it) and goes back to the list, or says why not. True from
-- `store.set` means that the device has it, not that it is on the card: the list shows that.
local function change(key, text)
  local ok, why = store.set(key, text)
  if ok then
    show_list()
  else
    ui.dialog{text = "This did not work: " .. why .. ".", buttons = {"OK"}}
  end
end

-- The page of one note. `old` is its text, nil for a new one.
local function show_note(key, old)
  if waiting then timer.cancel(waiting) end
  local function save()
    local text = ui.value("text")
    if text == "" then
      ui.dialog{text = "Type something first.", buttons = {"OK"}}
    else
      -- Store it when the user says so, not at the end: nothing tells an app that it is closed.
      change(key, text)
    end
  end

  local items = {
    ui.label{text = old and "Edit the note:" or "A new note:"},
    ui.field{id = "text", text = old or "", max = MAX_TEXT, on_enter = save},
    ui.button{text = "Save", on_click = save},
  }
  if old then
    items[#items + 1] = ui.button{text = "Delete", on_click = function()
      ui.dialog{
        text = "Delete this note?",
        buttons = {"Keep", "Delete"},  -- the first one has the focus: make it the harmless one
        on_pick = function(i) if i == 2 then change(key, nil) end end,
      }
    end}
  end

  ui.page{items = items, back = function()
    if ui.value("text") == (old or "") then return show_list() end
    ui.dialog{
      text = "Leave without saving?",
      buttons = {"Stay", "Leave"},
      on_pick = function(i) if i == 2 then show_list() end end,
    }
  end}
end

-- Looks again until everything is on the card. Without a card that is never, and the notes are gone
-- when the app is closed.
local function wait_for_card()
  waiting = timer.after(3000, function()
    if store.saved() then show_list() else wait_for_card() end
  end)
end

-- The first page. It has no `back`, so Backspace closes the app.
function show_list()
  if waiting then timer.cancel(waiting) end
  local keys, why = sorted_keys()
  if not keys then
    ui.page{items = {ui.label{text = "Your notes cannot be read: " .. why .. "."}}}
    return
  end
  local rows = {}
  for i, key in ipairs(keys) do
    local text = store.get(key)
    -- A row that is too long is refused, not cut. The keyboard has only ASCII, so bytes will do.
    rows[i] = #text <= ROW and text or text:sub(1, ROW - 3) .. "..."
  end

  local items = {}
  if #keys < MAX_NOTES then
    local next_key = tostring((tonumber(keys[#keys]) or 0) + 1)
    items[1] = ui.button{id = "new", text = "New note", on_click = function()
      show_note(next_key)
    end}
  end
  if not store.saved() then
    items[#items + 1] = ui.label{text = "Not on the card yet", style = "small"}
    wait_for_card()
  end
  if #keys == 0 then
    items[#items + 1] = ui.label{text = "No notes yet.", style = "small"}
  else
    items[#items + 1] = ui.list{id = "notes", items = rows, on_pick = function(i)
      show_note(keys[i], store.get(keys[i]))
    end}
  end
  ui.page{items = items}
end

show_list()
