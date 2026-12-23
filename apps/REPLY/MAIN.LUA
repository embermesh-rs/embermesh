-- Quick replies: answers a message with a text that was used before, or a new one. An example of an
-- app that reads messages and asks to send one. It cannot send anything itself: the device shows
-- each message on a page of its own, and only the user can press "Send" there.

local RECENT = 40  -- so many messages back it looks for chats
local SHOWN = 3    -- so many messages of a chat are on its page
local KEPT = 8     -- so many texts are kept, the one used last first
local ROW = 40     -- as much as a row can show

local FIRST_TEXTS = {"Yes", "No", "On my way", "I will call you later"}

-- What the words of `send.ask` mean here.
local WHY = {
  ["wait"] = "Wait a few seconds, then try again.",
  ["off"] = "Nothing can be sent now. If you have said no three times, open this app again.",
  ["text"] = "Leave out spaces at the start and the end, and two in a row.",
  ["too big"] = "This is too long for this chat.",
  ["not found"] = "You cannot write to this chat.",
}

local show_chats, show_chat  -- the functions below call each other
local refresh                -- shows the page again; nil while that would take something away

-- A row that is too long is refused, not cut. A name can have any letters, so bytes will not do.
local function row(text)
  text = text:gsub("\n", " ")
  if utf8.len(text) <= ROW then return text end
  return text:sub(1, utf8.offset(text, ROW - 2) - 1) .. "..."
end

-- Shows a dialog. A new page would close it, so messages that come meanwhile have to wait.
local function tell(text)
  local later = refresh
  refresh = nil
  ui.dialog{text = text, buttons = {"OK"}, on_pick = function()
    refresh = later
    if refresh then refresh() end
  end}
end

-- The texts to choose from: one entry of `store`, with a line for each.
local function texts()
  local saved = store.get("texts")
  if not saved then return FIRST_TEXTS end
  local list = {}
  for line in saved:gmatch("[^\n]+") do list[#list + 1] = line end
  return list
end

-- Puts a text first. If it cannot be stored, it is only not there the next time.
local function remember(text)
  local list = {text}
  for _, old in ipairs(texts()) do
    if old ~= text and #list < KEPT then list[#list + 1] = old end
  end
  store.set("texts", table.concat(list, "\n"))
end

-- Asks the user to send `text`. The app stands still until the answer comes.
local function ask(chat, text)
  local ok, why = send.ask{chat = chat.id, text = text, done = function(result)
    if result == "sent" then
      -- The radio has it. Whether it arrives is in the `state` of the message, later.
      remember(text)
      show_chat(chat)
    elseif result == "failed" then
      tell("It was not sent. Try again later.")
    elseif result == "timeout" then
      tell("It was not sent, because nobody answered.")
    end
    -- After "cancelled" the page is still there, and the user knows why.
  end}
  -- Nobody was asked. After a "no" that is so for 5 seconds, and after three until the next start.
  if not ok then tell(WHY[why] or "This did not work: " .. why .. ".") end
end

-- The page to write a new text on.
local function show_writing(chat)
  refresh = nil  -- the user is typing
  local function done()
    local text = ui.value("text")
    if text == "" then tell("Type something first.") else ask(chat, text) end
  end
  ui.page{
    items = {
      ui.label{text = "To " .. chat.name .. ":"},
      ui.field{id = "text", on_enter = done},
      ui.button{text = "Send...", on_click = done},
    },
    back = function() show_chat(chat) end,
  }
end

-- The page of one chat: its last messages, and what to answer.
function show_chat(chat)
  refresh = function() show_chat(chat) end
  local items = {ui.label{text = chat.name, style = "bold"}}
  local list = messages.list(chat.id)
  for i = math.max(1, #list - SHOWN + 1), #list do
    local m = list[i]
    local text = (m.out and "You" or m.from) .. ": " .. m.text
    if m.state == "failed" then text = text .. " (failed)" end
    items[#items + 1] = ui.label{text = text, style = "small"}
  end

  local answers, rows = texts(), {}
  for i, text in ipairs(answers) do rows[i] = row(text) end
  items[#items + 1] = ui.list{id = "texts", items = rows, on_pick = function(i)
    ask(chat, answers[i])
  end}
  items[#items + 1] = ui.button{id = "new", text = "Write a new one", on_click = function()
    show_writing(chat)
  end}
  ui.page{items = items, back = show_chats}
end

-- The chats somebody has written in lately, the last one first.
local function recent_chats()
  local chats, by_id = {}, {}
  local _, newest = messages.since()
  local last = newest - RECENT
  while last < newest do
    local list
    list, last = messages.since(last)  -- a few at a time
    for _, m in ipairs(list) do
      if not m.out then
        local chat = by_id[m.chat]
        if not chat then
          chat = {id = m.chat}
          by_id[m.chat], chats[#chats + 1] = chat, chat
        end
        -- In a channel the sender is not the name of the chat.
        local channel = m.chat:match("^#(%d+)$")
        chat.name = channel and "Channel " .. channel or m.from
        chat.row = row((channel and m.chat .. " " or "") .. m.from .. ": " .. m.text)
        chat.last = m.id
      end
    end
  end
  table.sort(chats, function(a, b) return a.last > b.last end)
  return chats
end

-- The first page. It has no `back`, so Backspace closes the app.
function show_chats()
  refresh = show_chats
  local chats, rows = recent_chats(), {}
  for i, chat in ipairs(chats) do rows[i] = chat.row end
  if #chats == 0 then
    ui.page{items = {ui.label{text = "Nobody has written lately."}}}
    return
  end
  ui.page{items = {
    ui.label{text = "Answer to:"},
    ui.list{id = "chats", items = rows, on_pick = function(i) show_chat(chats[i]) end},
  }}
end

messages.on(function() if refresh then refresh() end end)
show_chats()
