local t = {}
for i = 1, 200 do t[i] = ("x"):rep(1000) .. i end
print(table.unpack(t))
error(("x"):rep(100000), 0)
