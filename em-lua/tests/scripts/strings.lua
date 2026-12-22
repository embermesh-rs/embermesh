local s = ("héllo wörld "):rep(20)
for w in s:gmatch("%a+") do log(w:upper():reverse()) break end
log(s:find("(w%S+)%s", 5), s:match("^(h.-)o"), s:gsub("[%w]+", {["h"] = 1}):sub(-9))
log(s:gsub("(%w)(%w*)", "%2%1", 3), s:gsub("", "-"):len(), ("f(a(b)c)d"):match("%b()"))
log(("THE (quick) fox"):find("%f[%a]%a+%f[%A]"), ("x"):rep(3, ","))
print(string.format("%5d|%-5s|%05.1f|%x|%q|%g|%a|%c|%i|%%", 42, "ab", 3.14159, 255, "a\n\0b", 1e20, 0.5, 65, -7))
print(string.format("%q %q %q", 1 / 3, math.mininteger, 0 / 0), tostring(1e15), 2^63, -0.0)
local p = string.pack("<i4 >I2 z s1 d f j x !8 Xd", -2, 65535, "abc", "de", 1.5, 2.5, 99)
print(#p, string.unpack("<i4 >I2 z s1 d f j", p))
print(utf8.len(s), utf8.offset(s, 3), utf8.codepoint(s, 1, 4), utf8.char(228, 0x10FFFF))
for _, c in utf8.codes("aé€") do log(c) end
print(tonumber("0x1.8p3"), tonumber("z", 36), tonumber("1e"), "10" + 5, 7 // 0.0, -7 % 3, 7 // -2, 5 & 3.0)
print("a" < "b", "a\0b" < "a\0c", #"\u{7FFFFFFF}", "\x41\65\z
      B", [[
long]], [==[ ]] ]==])
