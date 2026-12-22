-- String positions around the ends of the string and of 32 bits.
-- positions.txt is what the lua of the Lua 5.4.9 sources, unchanged and in 64 bits, prints for it.
local far = {}
for _, big in ipairs{1 << 31, 1 << 32, 1 << 33, math.maxinteger - 3} do
  for d = -1, 3 do far[#far + 1] = big + d far[#far + 1] = -(big + d) end
end
far[#far + 1] = math.mininteger
local function out(...)
  local t = table.pack(...)
  for i = 1, t.n do t[i] = tostring(t[i]) end
  return table.concat(t, ',')
end
for _, s in ipairs{'abc', ''} do
  local places = {}
  for i = -#s - 3, #s + 3 do places[#places + 1] = i end
  table.move(far, 1, #far, #places + 1, places)
  for _, i in ipairs(places) do
    local all = {}
    for _, p in ipairs{'', 'c', '.', '$', '()'} do
      all[#all + 1] = out(s:find(p, i))
      all[#all + 1] = out(s:find(p, i, true))
      all[#all + 1] = out(s:match(p, i))
      local g = {}
      for m in s:gmatch(p, i) do g[#g + 1] = tostring(m) end
      all[#all + 1] = table.concat(g, ',')
    end
    all[#all + 1] = out(s:byte(i))
    for _, f in ipairs{'', 'b', 'z', 'c0', 's1'} do all[#all + 1] = out(pcall(string.unpack, f, s, i)) end
    for _, j in ipairs(places) do
      all[#all + 1] = s:sub(i, j) .. '/' .. out(s:byte(i, j))
    end
    print(#s, i, table.concat(all, ' '))
  end
end
