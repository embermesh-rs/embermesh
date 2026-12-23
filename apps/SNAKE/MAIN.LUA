-- Snake. The trackball or W, A, S, D steer; a click or Enter starts again.
-- Who leaves the field on one side comes back on the other.

local CELL, COLS, ROWS, TOP = 10, 32, 22, 20
local BLACK, WHITE, GREY, BROWN = 0x0000, 0xFFFF, 0x4208, 0x9A00
local GREEN, RED = 0x07E0, 0xF800
local STEP_MS = 150

-- A cell is one number: row * COLS + column.
local body      -- the snake: a list of cells, the head first
local taken     -- taken[cell] is true where the snake is
local food      -- a cell
local dx, dy    -- where the last step went
local turn      -- {dx, dy} for the next step
local timer_id  -- nil while nothing moves
local over      -- the game is lost
local score
local lost_best -- why the device did not take the best score, or nil

-- Nothing saved, or no way to read it: both give nil here, and the best score is 0.
local best = tonumber(store.get("best") or "") or 0

local function square(cell, color)
  gfx.rect(cell % COLS * CELL + 1, TOP + cell // COLS * CELL + 1, CELL - 2, CELL - 2, color)
end

local function show_score()
  gfx.rect(0, 0, 320, TOP - 1, GREY)
  gfx.text(6, 1, "Score " .. score, WHITE)
  if lost_best then
    gfx.text(130, 1, "Best " .. best .. ", not kept: " .. lost_best, WHITE)
  else
    gfx.text(220, 1, "Best " .. best, WHITE)
  end
end

-- In place of the score, so that it covers nothing of the field.
local function message(text)
  gfx.rect(0, 0, 320, TOP - 1, BROWN)
  gfx.text(6, 1, text, WHITE)
end

local function stop_moving()
  if timer_id then timer.cancel(timer_id) end
  timer_id = nil
end

local function place_food()
  local free = {}
  for cell = 0, COLS * ROWS - 1 do
    if not taken[cell] then free[#free + 1] = cell end
  end
  food = free[math.random(#free)]
  square(food, RED)
end

-- The whole picture. While the game runs, `step` draws only what changes.
local function draw()
  gfx.clear(BLACK)
  show_score()
  for _, cell in ipairs(body) do square(cell, GREEN) end
  square(food, RED)
end

local function lose()
  over = true
  stop_moving()
  message("Game over, score " .. score .. ". Click: play again")
  gfx.present()
end

local function step()
  dx, dy = turn[1], turn[2]
  local x, y = (body[1] % COLS + dx) % COLS, (body[1] // COLS + dy) % ROWS
  local head = y * COLS + x
  if head ~= food then  -- the tail moves on, so its cell is free
    local tail = table.remove(body)
    taken[tail] = nil
    square(tail, BLACK)
  end
  if taken[head] then return lose() end
  table.insert(body, 1, head)
  taken[head] = true
  square(head, GREEN)
  if head == food then
    score = score + 1
    if score > best then
      best = score
      -- Do it at once: nothing tells an app that it is about to be closed. True means that the
      -- device has the value in its memory. It writes it to the card within some seconds, if there
      -- is one then; store.saved() tells whether it has.
      local ok, why = store.set("best", tostring(best))
      lost_best = not ok and why or nil
    end
    show_score()
    if #body == COLS * ROWS then return lose() end  -- no room is left
    place_food()
  end
  -- present returns the pixels it has sent. None: the screen is dark. Wait for the player then,
  -- without a timer that would keep the device busy. The picture is sent again by itself when the
  -- screen is lit.
  if gfx.present() == 0 then
    stop_moving()
    message("Paused. Click: go on")
  end
end

local function go_on()
  draw()
  gfx.present()
  timer_id = timer.every(STEP_MS, step)
end

local function new_game()
  local middle = ROWS // 2 * COLS + COLS // 2
  body = {middle, middle - 1, middle - 2}
  taken = {[middle] = true, [middle - 1] = true, [middle - 2] = true}
  dx, dy, turn, over, score = 1, 0, {1, 0}, false, 0
  place_food()
  go_on()
end

local function steer(x, y)
  -- Not back into itself. It counts against the last step, not the last turn.
  if x * dx + y * dy == 0 then turn = {x, y} end
end

local keys = {w = {0, -1}, a = {-1, 0}, s = {0, 1}, d = {1, 0}}

input.on(function(kind, a, b)
  if kind == "ball" then
    if a ~= 0 then steer(a > 0 and 1 or -1, 0) else steer(0, b > 0 and 1 or -1) end
  elseif kind == "key" and keys[a] then
    steer(keys[a][1], keys[a][2])
  elseif kind == "click" or kind == "key" and a == "\r" then
    if over then new_game() elseif not timer_id then go_on() end
  end
end)

new_game()
